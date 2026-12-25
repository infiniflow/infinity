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

use super::*;
use crate::engine::pg_compat::materialization;

#[cfg(test)]
thread_local! {
    /// Rows whose text a `MATCH` path tokenised, so a test can prove the
    /// column form reads the inverted index instead of the rows.
    pub static MATCH_ROWS_TOKENIZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

tokio::task_local! {
    /// The timestamp the current statement reads at (`NewTxn::BeginTS`,
    /// `current_ts + 1` at its start). Reads under it hide rows created after
    /// that point and keep rows deleted after it; everything else - the bottom
    /// halves, the background tasks, a caller that reads directly - runs with
    /// `u64::MAX` and sees the latest state.
    ///
    /// A **task** local, not a thread local. A statement awaits (WAL, allocator,
    /// bottom, CPU decode), so it is resumed on whichever runtime worker is
    /// free; a thread local set on the thread that started it is not the value
    /// the rest of the statement reads, and the guard's `Drop` on a *different*
    /// thread restores a stale value into that thread's slot. That leak is
    /// visible: a later statement on the same worker inherited an old
    /// `read_ts`, `append_view::covers` compared a fresh commit ts against it,
    /// and every row it had just inserted was filtered out of the scan - the
    /// table read as empty right after a small insert.
    pub static READ_TS: u64;
}

tokio::task_local! {
    /// Set while a table is created from the SDK's physical type, where a
    /// sparse dimension of 0 is legal.
    ///
    /// A **task** local for the same reason as [`READ_TS`]: the check runs
    /// inside a statement, which may be resumed on another worker after an
    /// await, and a thread local set where the caller stood would not be the
    /// value the validation reads.
    pub static ALLOW_ZERO_SPARSE: bool;
}

thread_local! {
    /// (blocks loaded, postings decoded) for the current thread: the WAND prints
    /// them under INFINITY_WAND_STATS to show what a query actually pays for.
    pub(crate) static DECODE_STATS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Result of executing one statement.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    CreatedTable {
        id: u64,
        name: String,
    },
    CreatedDatabase {
        name: String,
    },
    DroppedDatabase {
        name: String,
    },
    CreatedIndex {
        name: String,
        table: String,
        column: String,
    },
    DroppedTable {
        name: String,
        existed: bool,
    },
    DroppedIndex {
        name: String,
        existed: bool,
    },
    Inserted {
        count: usize,
    },
    Deleted {
        count: usize,
    },
    Updated {
        count: usize,
    },
    /// A result set, as the engine's column-major [`Batch`] (the reference's
    /// `DataBlock`): one typed buffer per column plus its validity bitmap.
    ///
    /// The thrift writer packs those buffers straight into the `ColumnField`
    /// chunks it sends, so a scan never builds a `Value` per cell. The exits
    /// that still speak rows (the CLI, the `.slt` runner, HTTP, postgres) call
    /// [`Batch::rows`] or [`Batch::text_rows`] and materialise there.
    Rows {
        columns: Vec<String>,
        rows: Batch,
        /// Total rows matched before `LIMIT`/`OFFSET`, when the caller asked
        /// for the `total_hits_count` option. `None` when the option was off.
        total_hits_count: Option<usize>,
    },
}

/// Rows that are already display text, as `Value::Str` cells (which
/// `rows_text()` renders back unchanged).
pub(crate) fn text_rows(rows: Vec<Vec<String>>) -> Vec<Vec<Value>> {
    rows.into_iter()
        .map(|r| r.into_iter().map(Value::Str).collect())
        .collect()
}

/// The key that names a row delete in the transaction's command stream.
///
/// Nothing is ever written under it - the tombstone lives in the block's
/// `version` file - but the WAL builder reads the `del:` form as the signal to
/// emit the reference's `WalCmdDeleteV2` for that `(table, row id)`, and the
/// conflict check keys row deletes the same way.
pub(crate) fn wal_delete_key(table: &str, seq: usize) -> Vec<u8> {
    format!("del:{table}:{seq:016}").into_bytes()
}

/// The block mirror's append log: the cumulative row count after every append
/// transaction (`u64` each). The reference's `version` gets one `create` per
/// append (`BlockVersion::Append`), so the mirror needs the same boundaries.
pub(crate) fn appends_key(table: &str) -> Vec<u8> {
    format!("appends:{table}").into_bytes()
}

/// The commit timestamp of every append, one per entry of [`appends_key`].
///
/// A block's `version` file carries one `create` per append **stamped with
/// that append's commit timestamp**, so the mirror has to remember it; the
/// row-id log alone only knows the boundaries.
pub(crate) fn append_ts_key(table: &str) -> Vec<u8> {
    format!("append_ts:{table}").into_bytes()
}

/// Commit timestamp of the last `DumpIndex` that sealed this index, written
/// into the `idx_chunk|…|{chunk_id}` catalog value.
///
/// The reference stamps that value with the commit ts of the transaction whose
/// memory dump produced the chunk (`SegmentIndexMeta::AddChunkIndexID1`). The
/// port's chunks are re-published by the checkpoint mirror, so the transaction
/// that last sealed the index is the closest real ts it can name.
pub(crate) fn dump_ts_key(table: &str, index: &str) -> Vec<u8> {
    format!("dump_ts:{table}:{index}").into_bytes()
}

/// One byte per append, aligned with [`appends_key`]: `1` when the append came
/// from `COPY`/`IMPORT`, `0` when it came from `INSERT`/`UPDATE`.
///
/// The reference's null bitmap covers different bit ranges depending on that
/// provenance (see `ColumnBody::build_with`), so the block mirror needs it.
pub(crate) fn append_copy_key(table: &str) -> Vec<u8> {
    format!("append_copy:{table}").into_bytes()
}

/// The append/delete journals a table's block files record, rebuilt on first
/// use by [`Engine::ensure_journals`].
pub(crate) struct Journals {
    pub(crate) appends: Vec<u64>,
    pub(crate) append_ts: Vec<u64>,
    pub(crate) append_copy: Vec<u64>,
    pub(crate) deletes: Vec<u64>,
    pub(crate) delete_ts: Vec<u64>,
}

/// `rank_features` contribution from a row's JSON cell - the pre-index path,
/// kept only for the unit test that pins the JSON shape. The query path reads
/// the same weight back from the index's doc-payload column instead
/// (`RankFeatureDocIterator` equivalent).
#[cfg(test)]
pub(crate) fn rank_features_bonus(cell: &str, tags: &[(String, f64)]) -> f64 {
    let mut sum = 0.0;
    for (tag, weight) in tags {
        let key = format!("\"{tag}\"");
        let Some(pos) = cell.find(&key) else {
            continue;
        };
        let rest = cell[pos + key.len()..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let num: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || "+-.eE".contains(*c))
            .collect();
        if let Ok(v) = num.parse::<f64>() {
            sum += v * weight;
        }
    }
    sum
}

/// Reads a search-result row's hidden `#_score` column, one before the row id.
pub(crate) fn row_score(row: &[Value]) -> f64 {
    match row.iter().rev().nth(1) {
        Some(Value::Float(f)) => *f,
        Some(Value::Int(i)) => *i as f64,
        _ => 0.0,
    }
}

/// Whether a fusion child's scores are similarities (higher is better, so no
/// sign flip) rather than distances. Mirrors `PhysicalFusion`'s `min_heaps`:
/// `MATCH`/`MATCH TENSOR`/`MATCH SPARSE` are similarities, and an L2/Hamming
/// vector scan is a distance (`KnnExpression::IsKnnMinHeap`).
pub(crate) fn match_is_min_heap(m: &MatchClause) -> bool {
    if m.kind.eq_ignore_ascii_case("VECTOR") {
        let metric = arg_str(m.args.get(2)).unwrap_or_default();
        !matches!(
            metric.trim().to_ascii_lowercase().as_str(),
            "l2" | "hamming"
        )
    } else {
        true
    }
}

/// Renders an `f64` so that parsing the text back yields the same bits.
///
/// Rust's `Display` for floats is the shortest representation that round-trips,
/// which is what a stored row needs; six decimals (the `.slt` display form) is
/// not, and the reference stores the raw typed value.
///
/// A value that prints without a fraction (`1`, `-0`) gets one: the stored row
/// is parsed back by a numeric literal reader that tries integers first, which
/// would turn `-0` into an integer zero and lose the sign.
pub(crate) fn exact_float(f: f64) -> String {
    let text = format!("{f}");
    if f.is_finite() && !text.contains(['.', 'e', 'E']) {
        return format!("{text}.0");
    }
    text
}

/// Renders a numeric token with six decimals, falling back to the raw token.
pub(crate) fn fmt_float6(token: &str) -> String {
    match token.trim().parse::<f64>() {
        Ok(f) => format!("{f:.6}"),
        Err(_) => token.to_string(),
    }
}

/// Bracket depth at which each numeric leaf of a literal appears.
pub(crate) fn array_leaf_depths(text: &str) -> Vec<usize> {
    let mut depths = Vec::new();
    let mut depth = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            c if c.is_ascii_digit()
                || ((c == '-' || c == '.')
                    && matches!(chars.peek(), Some(x) if x.is_ascii_digit())) =>
            {
                while matches!(chars.peek(), Some(x) if x.is_ascii_digit() || *x == '.') {
                    chars.next();
                }
                depths.push(depth);
            }
            _ => {}
        }
    }
    depths
}

/// The elements of a brace array literal `{a,b,c}` (as `.slt` text), in order,
/// or `None` when the value is not brace-delimited.
pub(crate) fn brace_array_elems(cell: &str) -> Option<Vec<String>> {
    let t = cell.trim();
    let inner = t.strip_prefix('{')?.strip_suffix('}')?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    // Nested arrays (`{{1,2},{3,4}}`) only split at depth 0; an unmatched
    // closing brace is literal text, not a depth change.
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in inner.chars() {
        match c {
            '{' | '[' => {
                depth += 1;
                cur.push(c);
            }
            '}' | ']' => {
                if depth > 0 {
                    depth -= 1;
                }
                cur.push(c);
            }
            ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    Some(out.iter().map(|s| s.trim().to_string()).collect())
}

/// The innermost numeric groups of an array literal, in order, each as its list
/// of element tokens. A flat literal yields a single group.
pub(crate) fn innermost_groups(text: &str) -> Vec<Vec<String>> {
    let t = text.trim();
    let inner = t.strip_prefix('[').unwrap_or(t);
    let inner = inner.strip_suffix(']').unwrap_or(inner);
    if inner.trim().is_empty() {
        return Vec::new();
    }
    if inner.trim_start().starts_with('[') {
        split_top_level(inner)
            .iter()
            .flat_map(|g| innermost_groups(g))
            .collect()
    } else {
        let items: Vec<String> = inner
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        vec![items]
    }
}

/// Validates a tensor-like literal against its declared dimension: every
/// embedding must have exactly `dim` elements, and a flat literal must be a
/// whole multiple of `dim`. Non tensor-like columns always pass.
pub(crate) fn validate_tensor_dimension(type_text: &str, lit: &str) -> Result<()> {
    let up = type_text.to_ascii_uppercase();
    let embedding = up.starts_with("EMBEDDING") || up.starts_with("VECTOR");
    if !is_tensor_type(&up) && !embedding {
        return Ok(());
    }
    // Only array literals carry a dimension; NULL/default padding is left alone.
    if !lit.trim_start().starts_with('[') {
        return Ok(());
    }
    if up.starts_with("TENSORARRAY") {
        let depths = array_leaf_depths(lit);
        if !depths.is_empty() && depths.iter().any(|d| *d != 3) {
            return Err(Error::Invalid(
                "TENSORARRAY value must be nested as [[[…]]]".into(),
            ));
        }
    }
    let dim = match type_dim(type_text) {
        Some(d) if d > 0 => d,
        _ => return Ok(()),
    };
    let groups = innermost_groups(lit);
    if groups.len() == 1 {
        let n = groups[0].len();
        // An embedding is exactly `dim` wide; a tensor may hold k*dim elements.
        if n != 0 && embedding && n != dim {
            return Err(Error::Invalid(format!(
                "embedding dimension mismatch: expected {dim}, got {n}"
            )));
        }
        if n != 0 && !embedding && !n.is_multiple_of(dim) {
            return Err(Error::Invalid(format!(
                "tensor dimension mismatch: expected a multiple of {dim}, got {n}"
            )));
        }
    } else {
        for g in &groups {
            if g.len() != dim {
                return Err(Error::Invalid(format!(
                    "tensor dimension mismatch: expected {dim}, got {}",
                    g.len()
                )));
            }
        }
    }
    Ok(())
}

/// Truncates every numeric token in `s` to an integer.
pub(crate) fn truncate_numbers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' || c == '-' {
            num.push(c);
            continue;
        }
        if !num.is_empty() {
            match num.parse::<f64>() {
                Ok(f) => out.push_str(&(f.round() as i64).to_string()),
                Err(_) => out.push_str(&num),
            }
            num.clear();
        }
        out.push(c);
    }
    if !num.is_empty() {
        match num.parse::<f64>() {
            Ok(f) => out.push_str(&(f.round() as i64).to_string()),
            Err(_) => out.push_str(&num),
        }
    }
    out
}

pub(crate) fn brace_render(s: &str) -> String {
    let t = s.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return t.to_string();
    }
    t.chars()
        .map(|c| match c {
            '[' => '{',
            ']' => '}',
            other => other,
        })
        .collect()
}

/// Renders a `Value` as a JSON field value (strings quoted, arrays/objects raw).
/// Renders a cell as JSON. A sparse column (`[i:v,…]`) becomes a JSON object so
/// the line stays valid JSON and round-trips through `COPY … FROM … JSONL`.
pub(crate) fn json_value_typed(v: &Value, type_text: &str) -> String {
    if is_sparse_type(type_text) {
        if let Value::Str(s) = v {
            let t = s.trim();
            if t.starts_with('[') {
                let pairs: Vec<String> = t
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .split(',')
                    .filter(|x| !x.trim().is_empty())
                    .map(|kv| match kv.split_once(':') {
                        Some((i, val)) => format!("\"{}\" : {}", i.trim(), val.trim()),
                        None => format!("\"{}\" : 1", kv.trim()),
                    })
                    .collect();
                return format!("{{{}}}", pairs.join(","));
            }
        }
    }
    match v {
        Value::Str(s) => {
            let t = s.trim();
            if t.starts_with('[') || t.starts_with('{') {
                t.to_string()
            } else {
                let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            }
        }
        Value::Null => "null".to_string(),
        other => other.to_slt_string(),
    }
}

/// Maps an export path to a writable location that a later `COPY … FROM`
/// resolves: paths under the fixture root are redirected beneath
/// `INFINITY_DATA_DIR`, with parent directories created.
pub(crate) fn resolve_write_path(path: &str) -> std::path::PathBuf {
    let p = std::path::PathBuf::from(path);
    if let Ok(base) = std::env::var("INFINITY_DATA_DIR") {
        if let Some(rest) = path.strip_prefix("/var/infinity/test_data/") {
            let joined = std::path::PathBuf::from(&base).join(rest);
            if let Some(parent) = joined.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            return joined;
        }
    }
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    p
}

/// Renders a JSON scalar (or nested value) as a stored cell string.
pub(crate) fn json_scalar_text(v: &expression::json::Json) -> String {
    use expression::json::Json;
    match v {
        Json::Str(s) => s.clone(),
        Json::Int(i) => i.to_string(),
        Json::Float(f) => fmt_num(*f),
        Json::Bool(b) => b.to_string(),
        other => other.compact(),
    }
}

/// Recognises a bare `filter_text(…)`/`filter_fulltext(…)` predicate that needs
/// the full-text index to answer, returning what it asked for.
pub(crate) fn fulltext_index_call(p: &Predicate) -> Option<(String, String, String)> {
    let Predicate::IsTrue(ExprAst::Func { name, args }) = p else {
        return None;
    };
    let up = name.to_ascii_uppercase();
    if up != "FILTER_TEXT" && up != "FILTER_FULLTEXT" {
        return None;
    }
    let s = |i: usize| match args.get(i) {
        Some(ExprAst::Literal(Literal::Str(v))) => Some(v.clone()),
        _ => None,
    };
    let column = s(0)?;
    let query = s(1)?;
    let options = s(2)?;
    let field = column.trim();
    // Multi-field lists, boosts and `index=` compile to per-field nodes; this
    // fast path only handles one plain `col` / `col@index`.
    if field.is_empty()
        || field.contains(',')
        || field.contains('^')
        || planner::fulltext_index_option(&options).is_some()
    {
        return None;
    }
    let (col, hint) = match field.split_once('@') {
        Some((c, i)) => (c.trim().to_string(), Some(i.trim().to_string())),
        None => (field.to_string(), None),
    };
    if col.is_empty() {
        return None;
    }
    Some((
        col,
        query,
        format!("{}\u{1}{}", options, hint.unwrap_or_default()),
    ))
}

pub(crate) fn literal_to_block_value(
    lit: &Literal,
    lt: &::common::LogicalType,
    declared: &storage::wal::ddl_def::DataType,
) -> Option<storage::data_block::BlockValue> {
    use ::common::LogicalType as LT;
    use storage::data_block::BlockValue;
    Some(match (lt, lit) {
        (_, Literal::Null) => BlockValue::Null,
        (LT::Boolean, Literal::Int(i)) => BlockValue::Bool(*i != 0),
        (LT::Boolean, Literal::Str(s)) => BlockValue::Bool(match s.trim() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return None,
        }),
        (LT::TinyInt, Literal::Int(i)) => BlockValue::TinyInt(*i as i8),
        (LT::SmallInt, Literal::Int(i)) => BlockValue::SmallInt(*i as i16),
        (LT::Integer, Literal::Int(i)) => BlockValue::Int32(*i as i32),
        // An integer column truncates a fractional value, as the reference's
        // implicit cast does (`-6.3` -> `-6`).
        (LT::TinyInt, Literal::Float(f)) => BlockValue::TinyInt(*f as i8),
        (LT::SmallInt, Literal::Float(f)) => BlockValue::SmallInt(*f as i16),
        (LT::Integer, Literal::Float(f)) => BlockValue::Int32(*f as i32),
        (LT::BigInt, Literal::Int(i)) => BlockValue::Int(*i),
        (LT::BigInt, Literal::Float(f)) => BlockValue::Int(*f as i64),
        (LT::Float, Literal::Float(f)) => BlockValue::Float(*f as f32),
        (LT::Float, Literal::Int(i)) => BlockValue::Float(*i as f32),
        (LT::Double, Literal::Float(f)) => BlockValue::Double(*f),
        (LT::Double, Literal::Int(i)) => BlockValue::Double(*i as f64),
        (LT::Varchar, Literal::Str(s)) => BlockValue::Str(s.clone()),
        (LT::Date, Literal::Str(s)) => BlockValue::parse_text(s, LT::Date)?,
        (LT::Time, Literal::Str(s)) => BlockValue::parse_text(s, LT::Time)?,
        (LT::DateTime, Literal::Str(s)) => BlockValue::parse_text(s, LT::DateTime)?,
        (LT::Timestamp, Literal::Str(s)) => BlockValue::parse_text(s, LT::Timestamp)?,
        (LT::Json, Literal::Str(s)) => BlockValue::parse_text(s, LT::Json)?,
        (LT::Embedding(_), Literal::Vector(v)) => {
            BlockValue::Embedding(v.iter().map(|x| *x as f32).collect())
        }
        (LT::Embedding(_), Literal::Array(items)) => BlockValue::Embedding(
            items
                .iter()
                .map(|x| x.trim().parse::<f32>().ok())
                .collect::<Option<Vec<_>>>()?,
        ),
        // An UPDATE rewrites a stored row: the stored text of an EMBEDDING
        // cell comes back as `Value::Str` and therefore `Literal::Str`.
        // Only EMBEDDING(FLOAT) is represented losslessly by
        // `BlockValue::Embedding(Vec<f32>)`; other declared element types
        // (DOUBLE, Float16, integers, …) return `None` rather than silently
        // rounding to f32.
        (LT::Embedding(_), Literal::Str(s)) => match declared.type_info {
            storage::wal::ddl_def::TypeInfo::Embedding {
                element_type: storage::wal::ddl_def::EmbeddingDataType::Float,
                ..
            } => {
                let mut values = Vec::new();
                for token in s.split(['[', ']', ',']) {
                    let token = token.trim();
                    if token.is_empty() {
                        continue;
                    }
                    values.push(token.parse::<f32>().ok()?);
                }
                BlockValue::Embedding(values)
            }
            _ => return None,
        },
        _ => return None,
    })
}

/// Builds the reference's `DataBlock` columns from the insert's literals.
///
/// `None` means a column's value or type is outside what this path can
/// represent exactly (a `DECIMAL`'s scale, a tensor, a sparse vector, …); the
/// caller then keeps the text-column block, which replays but does not match
/// the reference's bytes.
pub(crate) fn typed_append_block(
    rows: &[Vec<Literal>],
    types: &[String],
) -> Option<Vec<storage::wal::block::BlockColumn>> {
    use storage::data_block::{Column, DataBlock};
    use storage::wal::block::{self, BlockColumn};
    use storage::wal::ddl_def::LogicalType as RefType;

    let declared: Vec<_> = types
        .iter()
        .map(|t| crate::wal_bridge::data_type_of_text(t))
        .collect::<Option<Vec<_>>>()?;
    let direct = |i: usize| {
        matches!(
            declared[i].logical_type,
            RefType::Tensor | RefType::TensorArray | RefType::MultiVector | RefType::Sparse
        )
    };
    if declared.len() != types.len() {
        return None;
    }
    for row in rows {
        if row.len() != declared.len() {
            return None;
        }
    }

    // The port's `DataBlock` has no tensor or sparse column, so those are built
    // straight into the reference form; everything else goes through it.
    let port_indexes: Vec<usize> = (0..types.len()).filter(|i| !direct(*i)).collect();
    let mut adapted: Vec<Option<BlockColumn>> = vec![None; types.len()];
    if !port_indexes.is_empty() {
        let mut columns = Vec::with_capacity(port_indexes.len());
        let mut logical_types = Vec::with_capacity(port_indexes.len());
        let mut port_types = Vec::with_capacity(port_indexes.len());
        for &i in &port_indexes {
            let lt = port_logical_type(&types[i])?;
            columns.push(Column::new(lt)?);
            logical_types.push(lt);
            port_types.push(declared[i].clone());
        }
        let mut block = DataBlock::new(columns, rows.len());
        for row in rows {
            for (slot, &i) in port_indexes.iter().enumerate() {
                block
                    .append_value(
                        slot,
                        literal_to_block_value(&row[i], &logical_types[slot], &port_types[slot])?,
                    )
                    .ok()?;
            }
        }
        block.finalize();
        for (slot, column) in block::from_data_block_with(&block, Some(&port_types))?
            .into_iter()
            .enumerate()
        {
            adapted[port_indexes[slot]] = Some(column);
        }
    }
    for i in 0..types.len() {
        if !direct(i) {
            continue;
        }
        let cells: Vec<&Literal> = rows.iter().map(|row| &row[i]).collect();
        adapted[i] = Some(match declared[i].logical_type {
            RefType::Sparse => sparse_column(&cells, &declared[i])?,
            _ => tensor_column(&cells, &declared[i])?,
        });
    }
    adapted.into_iter().collect()
}

/// [`typed_append_block`] for already-canonical `Value` rows.
///
/// Embedding cells arrive here as `Value::Embedding` raw bytes and are written
/// straight into the WAL's `ColumnValues::Embedding`, avoiding the
/// `Value::Embedding → Literal::Str → parse text` round trip.
pub(crate) fn typed_append_block_values(
    rows: &[Vec<Value>],
    types: &[String],
) -> Option<Vec<storage::wal::block::BlockColumn>> {
    use storage::data_block::{Column, DataBlock};
    use storage::wal::block::{self, BlockColumn};
    use storage::wal::ddl_def::LogicalType as RefType;

    let declared: Vec<_> = types
        .iter()
        .map(|t| crate::wal_bridge::data_type_of_text(t))
        .collect::<Option<Vec<_>>>()?;
    if declared.len() != types.len() {
        return None;
    }
    for row in rows {
        if row.len() != declared.len() {
            return None;
        }
    }
    let direct = |i: usize| {
        matches!(
            declared[i].logical_type,
            RefType::Tensor | RefType::TensorArray | RefType::MultiVector | RefType::Sparse
        )
    };
    let embedding = |i: usize| matches!(declared[i].logical_type, RefType::Embedding);

    let port_indexes: Vec<usize> = (0..types.len())
        .filter(|i| !direct(*i) && !embedding(*i))
        .collect();
    let mut adapted: Vec<Option<BlockColumn>> = vec![None; types.len()];
    if !port_indexes.is_empty() {
        let mut columns = Vec::with_capacity(port_indexes.len());
        let mut logical_types = Vec::with_capacity(port_indexes.len());
        let mut port_types = Vec::with_capacity(port_indexes.len());
        for &i in &port_indexes {
            let lt = port_logical_type(&types[i])?;
            columns.push(Column::new(lt)?);
            logical_types.push(lt);
            port_types.push(declared[i].clone());
        }
        let mut block = DataBlock::new(columns, rows.len());
        for row in rows {
            for (slot, &i) in port_indexes.iter().enumerate() {
                let lit = value_to_literal(row[i].clone());
                block
                    .append_value(
                        slot,
                        literal_to_block_value(&lit, &logical_types[slot], &port_types[slot])?,
                    )
                    .ok()?;
            }
        }
        block.finalize();
        for (slot, column) in block::from_data_block_with(&block, Some(&port_types))?
            .into_iter()
            .enumerate()
        {
            adapted[port_indexes[slot]] = Some(column);
        }
    }
    for i in 0..types.len() {
        if !direct(i) {
            continue;
        }
        let literals: Vec<Literal> = rows
            .iter()
            .map(|row| value_to_literal(row[i].clone()))
            .collect();
        let cells: Vec<&Literal> = literals.iter().collect();
        adapted[i] = Some(match declared[i].logical_type {
            RefType::Sparse => sparse_column(&cells, &declared[i])?,
            _ => tensor_column(&cells, &declared[i])?,
        });
    }
    for i in 0..types.len() {
        if !embedding(i) {
            continue;
        }
        let dt = &declared[i];
        let (dim, elem) = crate::blocks::embedding_shape(&types[i])?;
        let width = storage::definition::format::embedding_size(elem, dim);
        let mut data = Vec::with_capacity(rows.len().checked_mul(width)?);
        let mut nulls = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            match &row[i] {
                Value::Null => {
                    nulls.push(r as u32);
                    data.resize(data.len() + width, 0);
                }
                Value::Embedding {
                    dimension: d,
                    element_type: e,
                    bytes,
                } if *d == dim && *e == elem && bytes.len() == width => {
                    data.extend_from_slice(bytes);
                }
                value => {
                    let converted = normalize_value_for_column(value, types.get(i)).ok()?;
                    match &converted {
                        Value::Null => {
                            nulls.push(r as u32);
                            data.resize(data.len() + width, 0);
                        }
                        Value::Embedding {
                            dimension: d,
                            element_type: e,
                            bytes,
                        } if *d == dim && *e == elem && bytes.len() == width => {
                            data.extend_from_slice(bytes);
                        }
                        _ => return None,
                    }
                }
            }
        }
        let mut column = BlockColumn::embedding(dt.clone(), rows.len(), data);
        column.nulls = nulls;
        adapted[i] = Some(column);
    }
    adapted.into_iter().collect()
}

/// `TENSOR` / `TENSORARRAY` / `MULTIVECTOR`: the value's numbers are laid out
/// row-major in the heap and the slot counts how many `dim`-sized vectors it
/// holds (`TensorType{embedding_num, file_offset}`).
pub(crate) fn tensor_column(
    cells: &[&Literal],
    data_type: &storage::wal::ddl_def::DataType,
) -> Option<storage::wal::block::BlockColumn> {
    use storage::wal::block::{BlockColumn, ColumnValues};
    let dim = match &data_type.type_info {
        storage::wal::ddl_def::TypeInfo::Embedding { dimension, .. } => {
            usize::try_from(*dimension).ok()?
        }
        _ => return None,
    };
    if dim == 0 {
        return None;
    }
    let mut values = Vec::with_capacity(cells.len());
    let mut nulls = Vec::new();
    for (row, cell) in cells.iter().enumerate() {
        if matches!(cell, Literal::Null) {
            nulls.push(row as u32);
            values.push(None);
            continue;
        }
        let numbers = literal_numbers(cell)?;
        if numbers.len() % dim != 0 {
            return None;
        }
        let raw: Vec<u8> = numbers
            .iter()
            .flat_map(|x| (*x as f32).to_le_bytes())
            .collect();
        values.push(Some((u16::try_from(numbers.len() / dim).ok()?, raw)));
    }
    let mut column = BlockColumn::new(data_type.clone(), ColumnValues::tensors(&values));
    column.nulls = nulls;
    Some(column)
}

/// The numbers of a tensor literal, in declaration order.
pub(crate) fn literal_numbers(lit: &Literal) -> Option<Vec<f64>> {
    match lit {
        Literal::Vector(v) => Some(v.clone()),
        Literal::Int(i) => Some(vec![*i as f64]),
        Literal::Float(f) => Some(vec![*f]),
        Literal::Str(s) => parse_number_list(s),
        Literal::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                out.extend(parse_number_list(item)?);
            }
            Some(out)
        }
        Literal::Null => None,
    }
}

/// `"[1,2,3]"` (any nesting) -> its numbers in order.
pub(crate) fn parse_number_list(text: &str) -> Option<Vec<f64>> {
    let mut out = Vec::new();
    for token in text.split(['[', ']', ',']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        out.push(token.parse::<f64>().ok()?);
    }
    Some(out)
}

/// `"[1:0.5,3:0.25]"` -> `(index, value)` pairs.
pub(crate) fn literal_sparse_pairs(lit: &Literal) -> Option<Vec<(i64, f64)>> {
    let items: Vec<String> = match lit {
        Literal::Array(items) => items.clone(),
        Literal::Str(s) => s
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(',')
            .map(|s| s.to_string())
            .collect(),
        _ => return None,
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let (index, value) = item.trim().split_once(':')?;
        out.push((index.trim().parse().ok()?, value.trim().parse().ok()?));
    }
    Some(out)
}

pub(crate) fn pack_integer(
    out: &mut Vec<u8>,
    value: i64,
    kind: storage::wal::ddl_def::EmbeddingDataType,
) -> Option<()> {
    use storage::wal::ddl_def::EmbeddingDataType as E;
    match kind {
        E::Int8 | E::UInt8 => out.push(value as u8),
        E::Int16 => out.extend_from_slice(&(value as i16).to_le_bytes()),
        E::Int32 => out.extend_from_slice(&(value as i32).to_le_bytes()),
        E::Int64 => out.extend_from_slice(&value.to_le_bytes()),
        _ => return None,
    }
    Some(())
}

pub(crate) fn pack_float(
    out: &mut Vec<u8>,
    value: f64,
    kind: storage::wal::ddl_def::EmbeddingDataType,
) -> Option<()> {
    use storage::wal::ddl_def::EmbeddingDataType as E;
    match kind {
        E::Float => out.extend_from_slice(&(value as f32).to_le_bytes()),
        E::Double => out.extend_from_slice(&value.to_le_bytes()),
        E::Float16 => {
            out.extend_from_slice(&storage::format::f32_to_f16_bits(value as f32).to_le_bytes())
        }
        E::BFloat16 => {
            out.extend_from_slice(&(((value as f32).to_bits() >> 16) as u16).to_le_bytes())
        }
        _ => return None,
    }
    Some(())
}

/// Splits a table reference into the `(db_name, table_name)` pair the typed WAL
/// commands carry. A bare name belongs to `default_db`.
pub(crate) fn split_table_name(table: &str) -> (String, String) {
    match table.rsplit_once('.') {
        Some((db, name)) => (db.to_string(), name.to_string()),
        None => ("default_db".to_string(), table.to_string()),
    }
}

/// Rewrites a predicate's column positions through `pos` (scan index -> row
/// index), so a filter can run on the rows as they are laid out.
///
/// The scan hands its predicate down to the reader, which builds full-width
/// rows: without this the predicate would read the wrong columns whenever the
/// lowerer pruned some (the common case for a narrow projection).
pub(crate) fn remap_columns(expr: &Expr, pos: &[usize]) -> Expr {
    fn map(i: usize, pos: &[usize]) -> usize {
        pos.get(i).copied().unwrap_or(usize::MAX)
    }
    match expr {
        Expr::Column(i) => Expr::Column(map(*i, pos)),
        Expr::Literal(v) => Expr::Literal(v.clone()),
        Expr::Cmp(a, op, b) => Expr::Cmp(
            Box::new(remap_columns(a, pos)),
            *op,
            Box::new(remap_columns(b, pos)),
        ),
        Expr::And(a, b) => Expr::And(
            Box::new(remap_columns(a, pos)),
            Box::new(remap_columns(b, pos)),
        ),
        Expr::Or(a, b) => Expr::Or(
            Box::new(remap_columns(a, pos)),
            Box::new(remap_columns(b, pos)),
        ),
        Expr::Not(a) => Expr::Not(Box::new(remap_columns(a, pos))),
        Expr::IsNull(a, negated) => Expr::IsNull(Box::new(remap_columns(a, pos)), *negated),
        Expr::Like(a, b, esc, negated) => Expr::Like(
            Box::new(remap_columns(a, pos)),
            Box::new(remap_columns(b, pos)),
            *esc,
            *negated,
        ),
        Expr::In(a, list, negated) => Expr::In(
            Box::new(remap_columns(a, pos)),
            list.iter().map(|e| remap_columns(e, pos)).collect(),
            *negated,
        ),
        Expr::Binary(a, op, b) => Expr::Binary(
            Box::new(remap_columns(a, pos)),
            *op,
            Box::new(remap_columns(b, pos)),
        ),
        Expr::Func { name, args } => Expr::Func {
            name: name.clone(),
            args: args.iter().map(|e| remap_columns(e, pos)).collect(),
        },
        Expr::FullText(i, query, opts) => Expr::FullText(map(*i, pos), query.clone(), opts.clone()),
        Expr::Regex(i, pattern) => Expr::Regex(map(*i, pos), Box::new(remap_columns(pattern, pos))),
    }
}

/// The comparisons a block prefilter can answer, out of a scan predicate.
///
/// Only conjunctions are pushed down (`a AND b`): a disjunction could be
/// refuted per branch, but the filter operator keeps it, so leaving it out is
/// both sound and simple. An operator the prefilter cannot answer (`NE`, `LIKE`,
/// `IN`, …) makes its conjunct disappear — the scan then reads more blocks, not
/// fewer rows.
/// The columns a predicate reads.
///
/// A scan only has to decode the columns its projection and its predicate
/// touch; the rest of a wide row (an embedding, a tensor) costs nothing.
pub(crate) fn predicate_columns(expr: &Expr, out: &mut Vec<usize>) {
    match expr {
        Expr::Column(i) => out.push(*i),
        Expr::Literal(_) => {}
        Expr::Cmp(a, _, b)
        | Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Like(a, b, ..)
        | Expr::Binary(a, _, b) => {
            predicate_columns(a, out);
            predicate_columns(b, out);
        }
        Expr::Not(a) | Expr::IsNull(a, _) => predicate_columns(a, out),
        Expr::In(a, list, _) => {
            predicate_columns(a, out);
            for e in list {
                predicate_columns(e, out);
            }
        }
        Expr::Func { args, .. } => {
            for e in args {
                predicate_columns(e, out);
            }
        }
        Expr::FullText(i, ..) => out.push(*i),
        Expr::Regex(i, _) => out.push(*i),
    }
}

pub(crate) fn prune_conditions(
    pred: &Expr,
    columns: &[String],
) -> Vec<crate::fast_rough_filter::PruneCond> {
    use crate::fast_rough_filter::{PruneCond, PruneOp};
    let mut out = Vec::new();
    let mut stack = vec![pred];
    while let Some(expr) = stack.pop() {
        match expr {
            Expr::And(a, b) => {
                stack.push(a);
                stack.push(b);
            }
            Expr::Cmp(left, op, right) => {
                let (column, value, op) = match (&**left, &**right) {
                    (Expr::Column(i), Expr::Literal(v)) => (*i, v, *op),
                    (Expr::Literal(v), Expr::Column(i)) => (
                        *i,
                        v,
                        match op {
                            parser::CmpOp::Lt => parser::CmpOp::Gt,
                            parser::CmpOp::Le => parser::CmpOp::Ge,
                            parser::CmpOp::Gt => parser::CmpOp::Lt,
                            parser::CmpOp::Ge => parser::CmpOp::Le,
                            other => *other,
                        },
                    ),
                    _ => continue,
                };
                let op = match op {
                    parser::CmpOp::Eq => PruneOp::Eq,
                    parser::CmpOp::Lt => PruneOp::Lt,
                    parser::CmpOp::Le => PruneOp::Le,
                    parser::CmpOp::Gt => PruneOp::Gt,
                    parser::CmpOp::Ge => PruneOp::Ge,
                    parser::CmpOp::Ne => continue,
                };
                let Some(name) = columns.get(column) else {
                    continue;
                };
                out.push(PruneCond {
                    column: name.clone(),
                    op,
                    value: value.clone(),
                });
            }
            _ => {}
        }
    }
    out
}

pub(crate) fn encode_row(row: &[Literal], types: &[String]) -> String {
    // `row_text::encode`, not a plain join: a VARCHAR cell may contain a TAB,
    // and a TAB inside a cell is indistinguishable from the separator.
    let cells: Vec<String> = row
        .iter()
        .enumerate()
        .map(|(i, v)| encode_cell_stored(v, types.get(i).map(String::as_str)))
        .collect();
    common::row_text::encode(&cells)
}

/// Builds a typed WAL block with one text column and its own null bitmap per
/// column. Older builds replay these columns through their text path without
/// narrowing embeddings through `f32`; the per-column bitmap keeps SQL NULL
/// distinct from the VARCHAR text `null`.
pub(crate) fn text_columns_wal_block(
    rows: &[Vec<Value>],
    types: &[String],
) -> Option<Vec<storage::wal::block::BlockColumn>> {
    use storage::wal::block::{BlockColumn, ColumnValues};
    use storage::wal::ddl_def::{DataType, LogicalType, TypeInfo};
    if rows.iter().any(|row| row.len() != types.len()) {
        return None;
    }
    let mut columns = Vec::with_capacity(types.len());
    for (i, ty) in types.iter().enumerate() {
        let mut texts: Vec<Option<String>> = Vec::with_capacity(rows.len());
        let mut nulls = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            if matches!(row[i], Value::Null) {
                nulls.push(r as u32);
                texts.push(None);
                continue;
            }
            if is_embedding_type(ty) {
                let value = normalize_value_for_column(&row[i], Some(ty)).ok()?;
                match &value {
                    Value::Null => {
                        nulls.push(r as u32);
                        texts.push(None);
                    }
                    Value::Embedding { .. } => texts.push(Some(value.to_slt_string())),
                    _ => return None,
                }
                continue;
            }
            let lit = value_to_literal(row[i].clone());
            texts.push(Some(encode_cell_stored(&lit, Some(ty.as_str()))));
        }
        let cells: Vec<Option<&str>> = texts.iter().map(|text| text.as_deref()).collect();
        let mut column = BlockColumn::new(
            DataType {
                logical_type: LogicalType::Varchar,
                type_info: TypeInfo::None,
            },
            ColumnValues::varchars(&cells),
        );
        column.nulls = nulls;
        columns.push(column);
    }
    Some(columns)
}

/// The stored text of one cell, normalised by its declared type.
///
/// Split out of [`encode_row`] so a bulk `COPY` can render the text the block
/// writer needs and the value the append buffer needs in one pass: it used to
/// join the row into text and then parse that text back into `Value`s.
pub(crate) fn encode_cell_stored(v: &Literal, ty: Option<&str>) -> String {
    {
        let s = v.to_slt_string();
        // A `NULL` is a null bit in storage and no type may re-spell it: the
        // datetime normaliser fills a missing time part, so `null` came back as
        // the text `null 00:00:00` - a value, not a NULL
        // (`test_null_temporal_columns`).
        if matches!(v, Literal::Null) {
            return s;
        }
        match ty {
            // Rows are stored as text, but the reference stores the typed
            // value, so the text has to round-trip exactly: `to_slt_string`
            // renders six decimals for `.slt` *display* and would round a
            // value such as `1.0 / 3.0` at insert time. Display still goes
            // through `to_slt_string`; only storage takes this path.
            Some(t) if is_float_type(t) => match v {
                Literal::Float(f) => exact_float(*f),
                // A value that arrived as text keeps its own digits, but is
                // normalised through `f64` so `1` and `1.0` store alike.
                _ => match s.trim().parse::<f64>() {
                    Ok(f) => exact_float(f),
                    Err(_) => s,
                },
            },
            Some(t) if is_array_type(t) => {
                let rendered = brace_render(&s);
                if array_elem_is_int(t) {
                    truncate_numbers(&rendered)
                } else {
                    rendered
                }
            }
            // JSON columns are stored compactly (sorted keys, no spaces)
            Some(t) if is_json_type(t) => match expression::json::parse(&s) {
                Some(j) => j.compact(),
                None => s,
            },
            Some(t) if is_datetime_type(t) => {
                parser::normalize_datetime(&t.to_ascii_uppercase(), &s)
            }
            Some(t) if is_sparse_type(t) => {
                let float = t.to_ascii_uppercase().contains("FLOAT")
                    || t.to_ascii_uppercase().contains("DOUBLE");
                match reshape_sparse(&s, float) {
                    Some(v) => v,
                    None => s,
                }
            }
            Some(t) if is_embedding_type(t) => {
                if is_bit_type(t) {
                    pack_bit_vector(&s)
                } else if declared_elem_is_int(t) {
                    // an integer element type truncates the stored values
                    truncate_numbers(&s)
                } else {
                    s
                }
            }
            Some(t) if is_tensor_type(t) => {
                let d = type_dim(t).unwrap_or(0);
                if is_bit_type(t) {
                    // `pack_bit_leaves` preserves the literal's nesting, so a
                    // `TENSORARRAY` (whose literal is already triple-nested)
                    // needs no extra wrapper.
                    reshape_bit_tensor(&s, d)
                } else {
                    reshape_tensor(&s, d)
                }
            }
            _ => s,
        }
    }
}

/// Whether a column's stored text is byte-for-byte its display text, so an
/// insert can reuse the one rendering it already has instead of formatting the
/// cell a second time.
///
/// True for the types whose [`encode_cell_stored`] arm returns `s` untouched -
/// which includes a float vector and a varchar, the wide columns an insert
/// spends its time on. False for the types that rewrite the value (float digit
/// normalisation, array braces, JSON compaction, datetime spelling, sparse
/// re-spelling, bit packing, tensor reshaping), where the stored text has to be
/// produced by [`encode_cell_stored`].
///
/// A `TENSOR`/`MULTIVECTOR` is **never** the display form: `to_slt_string`
/// renders the flat element list (`[0,1,…,15]`) while storage keeps the
/// sub-vector shape (`[[0,…,15]]`, or one row per sub-vector). Treating the two
/// as the same dropped the outer level, which is exactly what
/// `test_insert_tensor`/`test_insert_multivector` caught.
pub(crate) fn stored_text_is_display(ty: &str) -> bool {
    if is_float_type(ty)
        || is_array_type(ty)
        || is_json_type(ty)
        || is_datetime_type(ty)
        || is_sparse_type(ty)
        || is_tensor_type(ty)
    {
        return false;
    }
    if is_embedding_type(ty) {
        // `EMBEDDING`/`VECTOR` keep the rendered list; only the bit form is
        // packed and an integer element type truncates.
        return !is_bit_type(ty) && !declared_elem_is_int(ty);
    }
    true
}

/// Validates an embedding literal's text (`[a,b,c]` or BIT `[10110001]`):
/// every token must parse and the count must equal the declared dimension.
/// Unlike `encode_value_with_shape`, malformed input is rejected, not padded.
pub(crate) fn validate_embedding_literal_text(type_text: &str, text: &str) -> Result<()> {
    let Some((dim, elem)) = crate::blocks::embedding_shape(type_text) else {
        return Ok(());
    };
    let t = text.trim();
    if t.eq_ignore_ascii_case("null") {
        return Ok(());
    }
    let Some(inner) = t.strip_prefix('[').and_then(|r| r.strip_suffix(']')) else {
        return Err(Error::Invalid(format!(
            "not supported: column type '{}' requires an array value",
            type_text.trim()
        )));
    };
    let inner = inner.trim();
    let count = if elem == 0 && !inner.contains(',') {
        if inner.chars().any(|c| c != '0' && c != '1') {
            return Err(Error::Invalid(format!(
                "invalid embedding element in '{t}' for column type '{}'",
                type_text.trim()
            )));
        }
        inner.chars().count()
    } else if inner.is_empty() {
        0
    } else {
        let mut n = 0usize;
        for token in inner.split(',') {
            let token = token.trim();
            if token.is_empty() || token.parse::<f64>().is_err() {
                return Err(Error::Invalid(format!(
                    "invalid embedding element '{token}' for column type '{}'",
                    type_text.trim()
                )));
            }
            n += 1;
        }
        n
    };
    if dim > 0 && count != dim {
        return Err(Error::Invalid(format!(
            "embedding dimension mismatch: expected {dim}, got {count}"
        )));
    }
    Ok(())
}

/// Parses one embedding element (`[a,b,c]` or an array cell's `{a,b,c}`) into
/// its typed `Value`; `None` when it does not match the declaration.
pub(crate) fn embedding_value_from_text(declared: &str, text: &str) -> Option<Value> {
    let (dim, elem) = crate::blocks::embedding_shape(declared)?;
    let t = text.trim();
    let normalized = if t.starts_with('{') && t.ends_with('}') && t.len() >= 2 {
        format!("[{}]", &t[1..t.len() - 1])
    } else {
        t.to_string()
    };
    validate_embedding_literal_text(declared, &normalized).ok()?;
    let stored = encode_cell_stored(&Literal::Str(normalized), Some(declared));
    let column_type = crate::blocks::column_type_of(declared).unwrap_or(10);
    match crate::blocks::encode_value_with_shape(declared, Some((dim, elem)), column_type, &stored)
    {
        Ok(Some(bytes)) => Some(Value::Embedding {
            dimension: dim,
            element_type: elem,
            bytes,
        }),
        _ => None,
    }
}

/// One embedding literal as its typed raw bytes.
///
/// `Literal::Vector` is the normal Thrift/REST form and is encoded straight
/// from the numbers; text/array literals are normalised once and parsed into
/// bytes. PendingRows stores these bytes so query reads and checkpoints never
/// have to parse `[a,b,...]` text again.
fn literal_embedding_value(declared: &str, lit: &Literal) -> Result<Value> {
    let (dimension, element_type) = crate::blocks::embedding_shape(declared).ok_or_else(|| {
        Error::Invalid(format!("column type '{declared}' has no embedding shape"))
    })?;
    if matches!(lit, Literal::Null) {
        return Ok(Value::Null);
    }
    if let Literal::Vector(values) = lit {
        let width = storage::definition::format::embedding_size(element_type, dimension);
        if element_type == 0 {
            let mut bytes = vec![0u8; width];
            for k in 0..dimension.min(values.len()) {
                if values[k] != 0.0 {
                    bytes[k / 8] |= 1 << (k % 8);
                }
            }
            return Ok(Value::Embedding {
                dimension,
                element_type,
                bytes,
            });
        }
        let round = declared_elem_is_int(declared);
        let mut bytes = Vec::with_capacity(width);
        for k in 0..dimension {
            let mut value = values.get(k).copied().unwrap_or(0.0);
            if round {
                // Matches `truncate_numbers`, which rounds before narrowing.
                value = value.round();
            }
            storage::definition::format::push_embedding_element(&mut bytes, element_type, value);
        }
        return Ok(Value::Embedding {
            dimension,
            element_type,
            bytes,
        });
    }
    let rendered = match lit {
        Literal::Str(s) => s.clone(),
        other => other.to_slt_string(),
    };
    validate_embedding_literal_text(declared, &rendered)?;
    let stored = encode_cell_stored(lit, Some(declared));
    let column_type = crate::blocks::column_type_of(declared).unwrap_or(10);
    match crate::blocks::encode_value_with_shape(
        declared,
        Some((dimension, element_type)),
        column_type,
        &stored,
    )? {
        Some(bytes) => Ok(Value::Embedding {
            dimension,
            element_type,
            bytes,
        }),
        None => Ok(Value::Null),
    }
}

/// The stored value one INSERT cell becomes, applying the declaration's
/// conversion exactly as the append path already does before it enters the
/// Block buffer. Shared by the bottom-half publish and the typed-WAL input so
/// both see the same canonical value (and the same VARCHAR NULL / 'null'
/// distinction).
pub(crate) fn literal_cell_value(
    lit: &Literal,
    ren_str: &str,
    ty: Option<&String>,
) -> Result<Value> {
    if let Some(t) = ty {
        // JSON cells are stored and rendered as compact JSON text. Running
        // them through `parse_value` would turn `123` into an integer and
        // `null` into SQL NULL; only a real NULL literal is SQL NULL.
        if is_json_type(t) {
            return Ok(match lit {
                Literal::Null => Value::Null,
                _ => Value::Str(encode_cell_stored(lit, Some(t.as_str()))),
            });
        }
        if is_embedding_type(t) {
            return literal_embedding_value(t, lit);
        }
        // Integer columns truncate to i64 first; narrow columns then wrap
        // to their declared width. BIGINT keeps the i64 unchanged. Normalize
        // before both storage and WAL so neither retains a fractional value.
        let integer_cast: Option<fn(i64) -> i64> = match crate::blocks::engine::coercion_of(t) {
            crate::blocks::engine::Coercion::Narrow(narrow) => Some(narrow),
            _ if t.trim().eq_ignore_ascii_case("BIGINT")
                || t.trim().eq_ignore_ascii_case("INT64") =>
            {
                Some(|v| v)
            }
            _ => None,
        };
        if let Some(integer_cast) = integer_cast {
            let parsed = match lit {
                Literal::Null => return Ok(Value::Null),
                Literal::Int(v) => Some(*v),
                Literal::Float(v) => Some(*v as i64),
                Literal::Str(s) => {
                    let s = s.trim();
                    s.parse::<i64>()
                        .ok()
                        .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
                }
                Literal::Array(_) | Literal::Vector(_) => None,
            };
            if let Some(v) = parsed {
                return Ok(Value::Int(integer_cast(v)));
            }
        }
    }
    let keeps_text = ty.is_some_and(|t| crate::blocks::keeps_cell_text(t));
    Ok(match lit {
        Literal::Null => Value::Null,
        Literal::Int(v) => {
            if keeps_text {
                Value::Str(ren_str.to_string())
            } else if ty.is_some_and(|t| is_float_type(t)) {
                Value::Float(*v as f64)
            } else {
                Value::Int(*v)
            }
        }
        Literal::Float(v) => {
            if keeps_text {
                Value::Str(ren_str.to_string())
            } else {
                Value::Float(*v)
            }
        }
        Literal::Str(s) => {
            if keeps_text {
                Value::Str(s.clone())
            } else if ty.is_some_and(|t| !stored_text_is_display(t)) {
                parse_value(&encode_cell_stored(lit, ty.map(String::as_str)))
            } else if ty
                .is_some_and(|t| is_int_type_text(t) || is_float_type(t) || is_bool_type_text(t))
            {
                // Scalar validation trims numeric/boolean text; storage must
                // trim it too or `' 7 '` stays a string the typed WAL rejects.
                parse_value(s.trim())
            } else {
                parse_value(s)
            }
        }
        Literal::Array(_) | Literal::Vector(_) => {
            if ty.is_some_and(|t| !stored_text_is_display(t)) {
                Value::Str(encode_cell_stored(lit, ty.map(String::as_str)))
            } else {
                Value::Str(ren_str.to_string())
            }
        }
    })
}

/// Converts aligned INSERT literals to the same canonical `Value` rows that
/// `publish_literal_rows_with` places into the append buffer, including the
/// trailing defaults.
pub(crate) fn literal_rows_to_values(
    rows: &[Vec<Literal>],
    rendered: &[Vec<String>],
    types: &[String],
    defaults: &[Option<String>],
) -> Result<Vec<Vec<Value>>> {
    let mut out = Vec::with_capacity(rows.len());
    for (k, row) in rows.iter().enumerate() {
        let ren = rendered.get(k).map(Vec::as_slice).unwrap_or(&[]);
        let mut values: Vec<Value> = Vec::with_capacity(row.len().max(defaults.len()));
        for (i, lit) in row.iter().enumerate() {
            let ren_str = ren.get(i).map(String::as_str).unwrap_or("");
            values.push(literal_cell_value(lit, ren_str, types.get(i))?);
        }
        while values.len() < defaults.len() {
            let i = values.len();
            values.push(match defaults.get(i).and_then(|d| d.as_deref()) {
                Some(d) => Value::from_literal(&default_literal(d)),
                None => Value::Null,
            });
        }
        out.push(values);
    }
    Ok(out)
}

/// One UPDATE/INSERT value through the same declaration conversion: used for
/// assigned UPDATE values (which arrive as runtime `Value`s) before the
/// rewritten row is fed to the Block buffer, indexes and typed WAL.
pub(crate) fn normalize_value_for_column(value: &Value, ty: Option<&String>) -> Result<Value> {
    if let Some(t) = ty {
        if is_embedding_type(t) && matches!(value, Value::Embedding { .. }) {
            return convert_embedding_value(value, t);
        }
    }
    let lit = value_to_literal(value.clone());
    let rendered = lit.to_slt_string();
    literal_cell_value(&lit, &rendered, ty)
}

/// Casts a typed embedding cell to the destination declaration; rejects
/// dimension and byte-width mismatches.
fn convert_embedding_value(value: &Value, declared: &str) -> Result<Value> {
    let Value::Embedding {
        dimension,
        element_type,
        bytes,
    } = value
    else {
        return Ok(value.clone());
    };
    let (dim, elem) = crate::blocks::embedding_shape(declared).ok_or_else(|| {
        Error::Invalid(format!("column type '{declared}' has no embedding shape"))
    })?;
    if *dimension != dim {
        return Err(Error::Invalid(format!(
            "embedding dimension mismatch: source has {dimension}, column '{declared}' expects {dim}"
        )));
    }
    let src_width = storage::definition::format::embedding_size(*element_type, *dimension);
    if bytes.len() != src_width {
        return Err(Error::Invalid(format!(
            "invalid embedding byte length for column type '{declared}'"
        )));
    }
    let width = storage::definition::format::embedding_size(elem, dim);
    if *element_type == elem && bytes.len() == width {
        return Ok(value.clone());
    }
    let values = crate::blocks::embedding_value_f64(value).ok_or_else(|| {
        Error::Invalid(format!(
            "invalid embedding value for column type '{declared}'"
        ))
    })?;
    let mut out = Vec::with_capacity(width);
    if elem == 0 {
        out.resize(width, 0);
        for (k, raw) in values.iter().enumerate().take(dim) {
            if *raw != 0.0 {
                out[k / 8] |= 1 << (k % 8);
            }
        }
    } else {
        for raw in values.iter().take(dim) {
            // C++ Float -> Integer/BigInt uses nearbyint; narrower targets truncate.
            let value = if matches!(elem, 4 | 5) {
                raw.round_ties_even()
            } else {
                *raw
            };
            storage::definition::format::push_embedding_element(&mut out, elem, value);
        }
    }
    if out.len() != width {
        return Err(Error::Invalid(format!(
            "invalid embedding value for column type '{declared}'"
        )));
    }
    Ok(Value::Embedding {
        dimension: dim,
        element_type: elem,
        bytes: out,
    })
}

/// Whether every declared column is inside the scalar/JSON/EMBEDDING(FLOAT)
/// set whose canonical value can always be represented by the typed WAL
/// encoder. Other column sets keep their existing path untouched.
pub(crate) fn typed_wal_canonical_types(types: &[String]) -> bool {
    use storage::wal::ddl_def::{EmbeddingDataType, LogicalType as T, TypeInfo};
    !types.is_empty()
        && types.iter().all(|text| {
            let Some(dt) = crate::wal_bridge::data_type_of_text(text) else {
                return false;
            };
            match dt.logical_type {
                T::Boolean
                | T::TinyInt
                | T::SmallInt
                | T::Integer
                | T::BigInt
                | T::Float
                | T::Double
                | T::Varchar
                | T::Date
                | T::Time
                | T::DateTime
                | T::Timestamp
                | T::Json => true,
                T::Embedding => matches!(
                    dt.type_info,
                    TypeInfo::Embedding {
                        element_type: EmbeddingDataType::Float,
                        ..
                    }
                ),
                _ => false,
            }
        })
}

/// The reference's CSV cell parser for integer columns:
/// `ColumnVector::AppendByStringView` → `DataType::StringToValue<TinyIntT>`.
///
/// `std::from_chars` into the column's own width leaves the destination at its
/// initial 0 when the digits are out of range, and - because it still consumed
/// every digit - the reference's `ptr != end` check does not fire. So an
/// out-of-range cell is stored as 0, not wrapped and not rejected. Returns the
/// replacement cell when it applies.
pub(crate) fn zero_out_of_range_int(type_text: &str, cell: &str) -> Option<String> {
    let upper = type_text.trim().to_ascii_uppercase();
    let head = upper.split(['(', ',', ' ']).next().unwrap_or("").trim();
    let (min, max) = match head {
        "TINYINT" | "INT8" => (i64::from(i8::MIN), i64::from(i8::MAX)),
        "SMALLINT" | "INT16" => (i64::from(i16::MIN), i64::from(i16::MAX)),
        "INT" | "INTEGER" | "INT32" => (i64::from(i32::MIN), i64::from(i32::MAX)),
        // BIGINT is the widest: nothing can overflow it.
        _ => return None,
    };
    let n: i64 = cell.trim().parse().ok()?;
    (n < min || n > max).then(|| "0".to_string())
}

/// Renders a column default for `SHOW TABLE … COLUMNS`, mirroring the C++
/// `default_expr_->ToString()`. An absent default prints as `Null`; a sparse
/// default reproduces the C++ renderer, which (for float sparses) prints the
/// value before the index.
pub(crate) fn render_column_default(def: Option<&String>, type_text: &str) -> String {
    let Some(d) = def else {
        return "Null".to_string();
    };
    if !is_sparse_type(type_text) {
        return d.clone();
    }
    let t = d.trim();
    if t.is_empty() || t == "[]" {
        return "(empty)".to_string();
    }
    let inner = t.trim_start_matches('[').trim_end_matches(']');
    if inner.contains(':') {
        let pairs = parse_sparse_str(t);
        let body: Vec<String> = pairs.iter().map(|(i, v)| format!("{v:.6}:{i}")).collect();
        format!("[{}]", body.join(","))
    } else {
        let idx: Vec<String> = inner
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        format!("[{}]", idx.join(","))
    }
}

/// The knobs `SHOW CONFIGS` reports when the config file named none of them.
///
/// This is the one list of queryable knobs: `server`'s `CONFIG_KEYS` and the
/// CLI's `Config::config_values` both derive from it, so a knob cannot be
/// settable in one place and invisible in the other. The order is the
/// reference's alphabetical one, which is also what `BTreeMap` renders.
pub const QUERYABLE_CONFIG_KEYS: [&str; 7] = [
    "cache_result_capacity",
    "checkpoint_interval",
    "cleanup_interval",
    "compact_interval",
    "log_level",
    "result_cache",
    "wal_flush",
];

/// Rejects an out-of-range or malformed value for a **known** config key
/// (unknown keys are tolerated). Mirrors the C++ `Config` range checks
/// (`src/unit_test/main/config_ut.cpp::TestOutofRangeValues`): config values are
/// validated, never silently clamped.
pub(crate) fn invalid_config_value(key: &str, value: &str) -> Option<String> {
    match key.to_ascii_uppercase().as_str() {
        "RESULT_CACHE" => {
            let ok = matches!(
                value.to_ascii_lowercase().as_str(),
                "on" | "off" | "clear" | "suspend"
            );
            (!ok).then(|| {
                format!("invalid value '{value}' for result_cache (expected on|off|clear|suspend)")
            })
        }
        "CACHE_RESULT_CAPACITY" => match value.parse::<u64>() {
            Ok(n) if n >= 1 => None,
            _ => Some(format!(
                "invalid value '{value}' for cache_result_capacity (expected a positive integer)"
            )),
        },
        "CHECKPOINT_INTERVAL" | "CLEANUP_INTERVAL" | "COMPACT_INTERVAL" | "OPTIMIZE_INTERVAL" => {
            match value.parse::<u64>() {
                Ok(seconds) if i64::try_from(seconds).is_ok() => None,
                _ => Some(format!(
                    "invalid value '{value}' for {} (expected non-negative seconds within BIGINT range)",
                    key.to_ascii_uppercase()
                )),
            }
        }
        // `wal_flush` has a fixed vocabulary and is reported back verbatim, so a
        // value outside it would be stored and echoed as if it were real: `SET
        // CONFIG wal_flush bogus` used to leave `"wal_flush":"bogus"` in the
        // response. It is not a runtime knob in this port (the commit path reads
        // the transaction manager, not this map), which is why it is validated
        // here rather than applied - see `Engine::config_get`.
        "WAL_FLUSH" => txn::WalFlush::parse(value).err(),
        "LOG_LEVEL" => matches!(
            value.to_ascii_lowercase().as_str(),
            "trace" | "debug" | "info" | "warning" | "error" | "critical"
        )
        .then_some(())
        .map_or_else(
            || {
                Some(format!(
                    "invalid value '{value}' for log_level (expected trace|debug|info|warning|error|critical)"
                ))
            },
            |()| None,
        ),
        _ => None,
    }
}

/// True when a result is small enough to keep in the result cache. Caching a
/// whole-table `SELECT *` retains (and clones on each hit) hundreds of MB.
pub(crate) fn cacheable_result(res: &QueryResult) -> bool {
    matches!(res, QueryResult::Rows { rows, .. } if rows.len() <= 4096)
}

/// A wall-clock expression can change the final rows without a database write.
/// The plan's base-table scan cache is independent of these expressions.
pub(crate) fn select_reads_clock(stmt: &Statement) -> bool {
    let Statement::Select {
        items,
        from,
        join,
        where_pred,
        group_by,
        having,
        order_by,
        search,
        ctes,
        cross_tables,
        limit_expr,
        offset_expr,
        ..
    } = stmt
    else {
        return false;
    };
    let reads_clock = |name: &str, args: &[ExprAst]| {
        is_clock_function(name)
            || ((name.eq_ignore_ascii_case("SUBQUERY") || name.eq_ignore_ascii_case("EXISTS"))
                && matches!(args, [ExprAst::Literal(Literal::Str(sql))] if nested_select_reads_clock(sql)))
    };
    let derived_reads_clock = from
        .iter()
        .chain(join.iter().map(|join| &join.table))
        .chain(cross_tables)
        .any(|source| {
            source
                .split_whitespace()
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("select"))
                && nested_select_reads_clock(source)
        });
    items
        .iter()
        .any(|item| item.contains_function(&reads_clock))
        || where_pred
            .iter()
            .chain(having.as_deref())
            .any(|pred| pred.contains_function(&reads_clock))
        || group_by
            .iter()
            .chain(order_by.iter().filter_map(|key| key.expr.as_ref()))
            .chain(limit_expr)
            .chain(offset_expr)
            .any(|expr| expr.contains_function(&reads_clock))
        || search
            .iter()
            .flat_map(|search| &search.matches)
            .any(|term| {
                term.args.iter().any(|arg| {
                    arg.contains_function(&reads_clock)
                        || matches!(arg, ExprAst::Literal(Literal::Str(options))
                        if search_option(options, "filter").is_some_and(|sql| {
                            parse_filter_predicate(&sql)
                                .is_ok_and(|pred| pred.contains_function(&reads_clock))
                        }))
                }) || term
                    .filter
                    .as_ref()
                    .is_some_and(|pred| pred.contains_function(&reads_clock))
            })
        || ctes.iter().any(|cte| select_reads_clock(&cte.query))
        || derived_reads_clock
}

fn is_clock_function(name: &str) -> bool {
    ["current_date", "current_time", "current_timestamp"]
        .iter()
        .any(|clock| name.eq_ignore_ascii_case(clock))
}

/// Scalar subqueries and derived tables carry SQL until execution. Inspect
/// their parsed expressions before deciding whether to cache the outer query.
fn nested_select_reads_clock(sql: &str) -> bool {
    parser::parse_one(sql).is_ok_and(|stmt| select_reads_clock(&stmt))
}

/// True when a statement is a search: a `SELECT` carrying a `SEARCH` clause.
///
/// These are the reads the memory governor admits like writes. The distinction
/// is allocation shape, not cost: a search builds a `top-k` heap and a candidate
/// set per statement, which the reclaim ladder cannot see and cannot free, while
/// a plain `SELECT` is bounded by the table and by its `LIMIT` and is what an
/// operator reads the engine with when memory is already tight.
pub(crate) fn is_search(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Select {
            search: Some(_),
            ..
        }
    )
}

/// True when a statement can change data or metadata and therefore invalidates
/// cached `SELECT` results.
pub(crate) fn invalidates_result_cache(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Insert { .. }
            | Statement::InsertSelect { .. }
            | Statement::Delete { .. }
            | Statement::Update { .. }
            | Statement::CreateTable { .. }
            | Statement::CreateTableAs { .. }
            | Statement::CreateView { .. }
            | Statement::DropView { .. }
            | Statement::DropTable { .. }
            | Statement::AlterTableAdd { .. }
            | Statement::AlterTableDropColumn { .. }
            | Statement::RenameTable { .. }
            | Statement::CreateIndex { .. }
            | Statement::DropIndex { .. }
            | Statement::CreateDatabase { .. }
            | Statement::DropDatabase { .. }
            | Statement::CreateCollection { .. }
            | Statement::DropCollection { .. }
            | Statement::CreateSnapshot { .. }
            | Statement::CreateDatabaseSnapshot { .. }
            | Statement::CreateSystemSnapshot { .. }
            | Statement::DropSnapshot { .. }
            | Statement::RestoreSnapshot { .. }
            | Statement::RestoreDatabaseSnapshot { .. }
            | Statement::RestoreSystemSnapshot { .. }
            | Statement::Copy { from: true, .. }
    )
}

/// Evaluates a Lucene `minimum_should_match` spec against the number of
/// optional clauses, returning how many terms a document must match.
///
/// The spec is a whitespace-separated list of clauses evaluated in order; the
/// last one that applies wins. Each clause is `[n<]value` where `value` is a
/// non-negative count, a negative count (`optional - n`), or a percentage of
/// the optional count (negative percentages subtract from it).
pub(crate) fn minimum_should_match(spec: &str, optional: usize) -> usize {
    if optional == 0 {
        return 0;
    }
    let clause_value = |value: &str| -> Option<usize> {
        let (num, pct) = match value.strip_suffix('%') {
            Some(n) => (n, true),
            None => (value, false),
        };
        let n: i64 = num.trim().parse().ok()?;
        if pct {
            let scaled = (optional as f64 * n.unsigned_abs() as f64 / 100.0).floor() as i64;
            Some(if n < 0 {
                (optional as i64 - scaled).max(0) as usize
            } else {
                scaled.max(0) as usize
            })
        } else {
            Some(if n < 0 {
                (optional as i64 + n).max(0) as usize
            } else {
                n as usize
            })
        }
    };
    let mut required = 1usize.min(optional);
    for clause in spec.split_whitespace() {
        match clause.split_once('<') {
            Some((cond, rest)) => {
                let cond: i64 = match cond.trim().parse() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if optional as i64 > cond {
                    match clause_value(rest.trim()) {
                        Some(v) => required = v.min(optional),
                        None => continue,
                    }
                } else {
                    required = optional;
                }
            }
            None => match clause_value(clause) {
                Some(v) => required = v.min(optional),
                None => continue,
            },
        }
    }
    required
}

/// True when the select list references the `ROW_ID()` pseudo-column.
pub(crate) fn uses_row_id(items: &[SelectItem]) -> bool {
    fn in_expr(e: &ExprAst) -> bool {
        match e {
            ExprAst::Func { name, args } => {
                name.eq_ignore_ascii_case("ROW_ID") || args.iter().any(in_expr)
            }
            ExprAst::Column(c) => c.eq_ignore_ascii_case("_row_id"),
            ExprAst::Binary(a, _, b)
            | ExprAst::Cmp(a, _, b)
            | ExprAst::And(a, b)
            | ExprAst::Or(a, b) => in_expr(a) || in_expr(b),
            ExprAst::Not(a) => in_expr(a),
            _ => false,
        }
    }
    items.iter().any(|it| match it {
        SelectItem::Func { name, .. } => name.eq_ignore_ascii_case("ROW_ID"),
        SelectItem::Column(name) => name.eq_ignore_ascii_case("_row_id"),
        SelectItem::Expr(e) => in_expr(e),
        _ => false,
    })
}

/// Which of the two timestamp pseudo-columns the select list references.
///
/// They are hidden scan columns on every table, like `ROW_ID`, so the scan has
/// to append them before the projection is built.
pub(crate) fn uses_timestamps(items: &[SelectItem]) -> (bool, bool) {
    fn in_expr(e: &ExprAst) -> (bool, bool) {
        match e {
            ExprAst::Func { name, args } => {
                let create = name.eq_ignore_ascii_case("CREATE_TIMESTAMP");
                let delete = name.eq_ignore_ascii_case("DELETE_TIMESTAMP");
                let (c, d) = args
                    .iter()
                    .map(in_expr)
                    .fold((false, false), |(c, d), (c2, d2)| (c || c2, d || d2));
                (create || c, delete || d)
            }
            ExprAst::Column(c) => (
                c.eq_ignore_ascii_case("_create_timestamp"),
                c.eq_ignore_ascii_case("_delete_timestamp"),
            ),
            ExprAst::Binary(a, _, b)
            | ExprAst::Cmp(a, _, b)
            | ExprAst::And(a, b)
            | ExprAst::Or(a, b) => {
                let (c1, d1) = in_expr(a);
                let (c2, d2) = in_expr(b);
                (c1 || c2, d1 || d2)
            }
            ExprAst::Not(a) => in_expr(a),
            _ => (false, false),
        }
    }
    items
        .iter()
        .map(|it| match it {
            SelectItem::Func { name, .. } => (
                name.eq_ignore_ascii_case("CREATE_TIMESTAMP"),
                name.eq_ignore_ascii_case("DELETE_TIMESTAMP"),
            ),
            SelectItem::Column(name) => (
                name.eq_ignore_ascii_case("_create_timestamp"),
                name.eq_ignore_ascii_case("_delete_timestamp"),
            ),
            SelectItem::Expr(e) => in_expr(e),
            _ => (false, false),
        })
        .fold((false, false), |(c, d), (c2, d2)| (c || c2, d || d2))
}

/// The name the reference prints for a column: the last identifier of a
/// qualified reference (`t.a` → `a`), without quoting.
pub(crate) fn bare_column_name(name: &str) -> String {
    let name = name.rsplit('.').next().unwrap_or(name).trim();
    name.trim_matches('"').trim_matches('`').to_string()
}

/// The first column an expression reads, if any.
pub(crate) fn expr_column(e: &ExprAst) -> Option<String> {
    match e {
        ExprAst::Column(c) => Some(bare_column_name(c)),
        ExprAst::Func { args, .. } | ExprAst::Agg { args, .. } => args.iter().find_map(expr_column),
        ExprAst::Binary(a, _, b)
        | ExprAst::Cmp(a, _, b)
        | ExprAst::And(a, b)
        | ExprAst::Or(a, b) => expr_column(a).or_else(|| expr_column(b)),
        ExprAst::Not(a) => expr_column(a),
        ExprAst::Literal(_) => None,
    }
}

/// The first column an `INSERT … SELECT`'s select list reads, if any.
///
/// `SELECT *` counts: the binder expands it to the source's columns, whose
/// names `expanded` carries in order.
pub(crate) fn insert_select_column(query: &Statement, expanded: &[String]) -> Option<String> {
    let Statement::Select { items, .. } = query else {
        return None;
    };
    for item in items {
        match item {
            SelectItem::Star => {
                return Some(expanded.first().cloned().unwrap_or_else(|| "*".to_string()))
            }
            SelectItem::Column(name) => return Some(bare_column_name(name)),
            SelectItem::Expr(e) => {
                if let Some(column) = expr_column(e) {
                    return Some(column);
                }
            }
            SelectItem::Func { args, .. } => {
                if let Some(column) = args.iter().find_map(expr_column) {
                    return Some(column);
                }
            }
            SelectItem::Aggregate(agg) => {
                for expr in agg.arg_exprs.iter().flatten() {
                    if let Some(column) = expr_column(expr) {
                        return Some(column);
                    }
                }
                // `COUNT(*)` reads no column; any other plain argument does.
                if let Some(name) = agg.args.first().filter(|a| a.trim() != "*") {
                    return Some(bare_column_name(name));
                }
            }
            SelectItem::Literal(_) => {}
        }
    }
    None
}

/// Rewrites `UNNEST(col)` to the name of the column the expansion appends.
///
/// The SDKs turn `filter("uc2 > 1")` into `WHERE unnest(c2) > 1` (the alias is
/// replaced by the output expression), but the filter runs *after* the
/// expansion, where the values live in a synthetic column.
pub(crate) fn rewrite_unnest_expr(e: &ExprAst, col: &str, alias: &str) -> ExprAst {
    match e {
        ExprAst::Func { name, args }
            if name.eq_ignore_ascii_case("UNNEST")
                && args.len() == 1
                && matches!(&args[0], ExprAst::Column(c) if c.eq_ignore_ascii_case(col)) =>
        {
            ExprAst::Column(alias.to_string())
        }
        ExprAst::Func { name, args } => ExprAst::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_unnest_expr(a, col, alias))
                .collect(),
        },
        ExprAst::Binary(a, op, b) => ExprAst::Binary(
            Box::new(rewrite_unnest_expr(a, col, alias)),
            *op,
            Box::new(rewrite_unnest_expr(b, col, alias)),
        ),
        ExprAst::Cmp(a, op, b) => ExprAst::Cmp(
            Box::new(rewrite_unnest_expr(a, col, alias)),
            *op,
            Box::new(rewrite_unnest_expr(b, col, alias)),
        ),
        ExprAst::Not(a) => ExprAst::Not(Box::new(rewrite_unnest_expr(a, col, alias))),
        ExprAst::And(a, b) => ExprAst::And(
            Box::new(rewrite_unnest_expr(a, col, alias)),
            Box::new(rewrite_unnest_expr(b, col, alias)),
        ),
        ExprAst::Or(a, b) => ExprAst::Or(
            Box::new(rewrite_unnest_expr(a, col, alias)),
            Box::new(rewrite_unnest_expr(b, col, alias)),
        ),
        other => other.clone(),
    }
}

pub(crate) fn rewrite_unnest_pred(p: &Predicate, col: &str, alias: &str) -> Predicate {
    match p {
        Predicate::Cmp(a, op, b) => Predicate::Cmp(
            rewrite_unnest_expr(a, col, alias),
            *op,
            rewrite_unnest_expr(b, col, alias),
        ),
        Predicate::IsTrue(e) => Predicate::IsTrue(rewrite_unnest_expr(e, col, alias)),
        Predicate::IsNull(e, not) => Predicate::IsNull(rewrite_unnest_expr(e, col, alias), *not),
        Predicate::Like(a, b, esc, not) => Predicate::Like(
            rewrite_unnest_expr(a, col, alias),
            rewrite_unnest_expr(b, col, alias),
            *esc,
            *not,
        ),
        Predicate::In(e, list, not) => Predicate::In(
            rewrite_unnest_expr(e, col, alias),
            list.iter()
                .map(|x| rewrite_unnest_expr(x, col, alias))
                .collect(),
            *not,
        ),
        Predicate::Bool(a, op, b) => Predicate::Bool(
            Box::new(rewrite_unnest_pred(a, col, alias)),
            *op,
            Box::new(rewrite_unnest_pred(b, col, alias)),
        ),
        Predicate::Not(a) => Predicate::Not(Box::new(rewrite_unnest_pred(a, col, alias))),
    }
}

/// Runs `f` allowing a zero-dimension sparse column.
///
/// A task-local scope, not a flag with a restore: it has to follow the future
/// across its awaits, and the scope ends (panic included) when `f` does, so a
/// failed statement cannot leave the allowance on for the next task that runs
/// on the same worker.
pub async fn with_zero_dimension_sparse<T, F>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    // `scope` takes the value and the future by value; the value is `Copy`, so
    // a plain call is all that is needed.
    ALLOW_ZERO_SPARSE.scope(true, f).await
}

/// Rejects `AND`/`OR`/`NOT` with non-boolean operands (e.g. `c1 + 0.1 AND …`).
pub(crate) fn validate_boolean_expr(e: &ExprAst) -> Result<()> {
    match e {
        ExprAst::And(a, b) | ExprAst::Or(a, b) => {
            for x in [a.as_ref(), b.as_ref()] {
                if !is_boolean_expr(x) {
                    return Err(Error::Invalid(
                        "boolean operator requires boolean operands".into(),
                    ));
                }
                validate_boolean_expr(x)?;
            }
            Ok(())
        }
        ExprAst::Not(a) => {
            if !is_boolean_expr(a) {
                return Err(Error::Invalid("NOT requires a boolean operand".into()));
            }
            validate_boolean_expr(a)
        }
        ExprAst::Binary(a, _, b) | ExprAst::Cmp(a, _, b) => {
            validate_boolean_expr(a)?;
            validate_boolean_expr(b)
        }
        ExprAst::Func { args, .. } => {
            for a in args {
                validate_boolean_expr(a)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `DISTANCE()` requires a distance metric and `SIMILARITY()` a similarity
/// metric; reject the mismatch.
pub(crate) fn validate_search_pseudo_columns(s: &SearchClause, items: &[SelectItem]) -> Result<()> {
    let Some(m) = s.matches.first() else {
        return Ok(());
    };
    let is_sparse = m.kind.eq_ignore_ascii_case("SPARSE");
    let is_vector = m.kind.eq_ignore_ascii_case("VECTOR");
    if !is_vector && !is_sparse {
        return Ok(());
    }
    let metric = arg_str(m.args.get(if is_sparse { 1 } else { 2 }))
        .unwrap_or_else(|| if is_sparse { "ip".into() } else { "l2".into() })
        .to_ascii_lowercase();
    let distance_metric = matches!(metric.as_str(), "l2" | "hamming");
    for it in items {
        if let SelectItem::Func { name, .. } = it {
            let n = name.to_ascii_uppercase();
            if n == "DISTANCE" && !distance_metric {
                return Err(Error::Invalid(
                    "DISTANCE() requires a distance metric".into(),
                ));
            }
            if n == "SIMILARITY" && distance_metric {
                return Err(Error::Invalid(
                    "SIMILARITY() requires a similarity metric".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Validates an INSERT embedding literal without first rendering a
/// `Literal::Vector` to a large `[a,b,...]` string.
pub(crate) fn validate_insert_embedding_literal(type_text: &str, lit: &Literal) -> Result<()> {
    match lit {
        Literal::Null => Ok(()),
        Literal::Str(s) => {
            validate_insert_value(type_text, s.trim())?;
            validate_embedding_literal_text(type_text, s.trim())
        }
        Literal::Vector(values) => {
            let dim = type_dim(type_text).unwrap_or(0);
            if dim > 0 && !values.is_empty() && values.len() != dim {
                return Err(Error::Invalid(format!(
                    "embedding dimension mismatch: expected {dim}, got {}",
                    values.len()
                )));
            }
            Ok(())
        }
        other => {
            let rendered = other.to_slt_string();
            validate_insert_value(type_text, rendered.trim())?;
            validate_embedding_literal_text(type_text, rendered.trim())
        }
    }
}

/// Validates an INSERT value against its declared column type (dimension or
/// sparse index range).
pub(crate) fn validate_insert_value(type_text: &str, lit: &str) -> Result<()> {
    // A BOOLEAN cell must be `true`/`false`; the C++ CSV reader rejects anything
    // else with a parser error (`Boolean type should be true or false`).
    if type_text.trim().eq_ignore_ascii_case("BOOLEAN")
        || type_text.trim().eq_ignore_ascii_case("BOOL")
    {
        let v = lit.trim();
        // `NULL` arrives as literal text from the `INSERT` path, and the Thrift
        // wire encodes booleans as 1/0.
        if !v.is_empty()
            && !v.eq_ignore_ascii_case("true")
            && !v.eq_ignore_ascii_case("false")
            && !v.eq_ignore_ascii_case("null")
            && v != "1"
            && v != "0"
        {
            return Err(Error::Invalid(
                "parser: Boolean type should be true or false".into(),
            ));
        }
    }
    if is_sparse_type(type_text) {
        return validate_sparse_literal(type_text, lit);
    }
    // A scalar column rejects text that does not parse as its type: the
    // reference's `StringToValue` fails, surfacing as a conversion error.
    let upper = type_text.trim().to_ascii_uppercase();
    let v = lit.trim();
    if !v.is_empty() && !v.eq_ignore_ascii_case("null") {
        let integer = upper == "INT"
            || upper.starts_with("INTEGER")
            || upper.starts_with("TINYINT")
            || upper.starts_with("SMALLINT")
            || upper.starts_with("BIGINT")
            || upper.starts_with("HUGEINT");
        if integer && v.parse::<i64>().is_err() && v.parse::<f64>().is_err() {
            return Err(Error::Invalid(format!(
                "not supported type conversion: '{v}' to {}",
                upper
            )));
        }
        let floating = upper.starts_with("DOUBLE") || upper.starts_with("FLOAT");
        if floating && v.parse::<f64>().is_err() {
            return Err(Error::Invalid(format!(
                "not supported type conversion: '{v}' to {}",
                upper
            )));
        }
    }
    // A column that stores a vector/tensor/array cannot take a bare scalar;
    // the C++ engine rejects this as NOT_SUPPORTED.
    let v = lit.trim();
    if (is_embedding_type(type_text)
        || is_tensor_type(type_text)
        || is_array_type(type_text)
        || is_sparse_type(type_text))
        && !v.is_empty()
        && !v.eq_ignore_ascii_case("null")
        && !v.starts_with('[')
    {
        return Err(Error::Invalid(format!(
            "not supported: column type '{}' requires an array value",
            type_text.trim()
        )));
    }
    validate_tensor_dimension(type_text, lit)
}

/// C++ `DataType::SupportBloomFilter()` (`data_type.h:149`): the types
/// `CREATE TABLE … WITH (bloom_filter_columns = …)` accepts. `DECIMAL` and
/// `HUGEINT` are on the reference's list but its DDL rejects both column types,
/// so they cannot be reached.
pub(crate) fn supports_bloom_filter(type_text: &str) -> bool {
    let t = type_text.trim().to_ascii_uppercase();
    let head = t.split(['(', ',']).next().unwrap_or("").trim();
    matches!(
        head,
        "BOOLEAN"
            | "TINYINT"
            | "SMALLINT"
            | "INTEGER"
            | "INT"
            | "BIGINT"
            | "HUGEINT"
            | "DECIMAL"
            | "VARCHAR"
            | "DATE"
            | "TIME"
            | "DATETIME"
            | "TIMESTAMP"
    )
}

/// The per-column `build_bloom_filter_` flags from `CREATE TABLE … WITH
/// (bloom_filter_columns = 'c1, c2')` (`logical_planner_impl.cpp:690`).
///
/// The reference splits the value on `,`, trims spaces (only spaces), resolves
/// each name to a column id, sorts and dedupes the ids, and refuses a type that
/// cannot carry a bloom filter. A repeated property name is a syntax error and
/// unknown names are ignored.
pub(crate) fn bloom_filter_flags(
    opts: &[(String, String)],
    names: &[String],
    types: &[String],
    table: &str,
) -> Result<Vec<bool>> {
    let mut flags = vec![false; names.len()];
    let mut seen: std::collections::HashSet<&str> = Default::default();
    for (key, value) in opts {
        if !seen.insert(key.as_str()) {
            return Err(Error::Invalid(format!(
                "Duplicate table property param name: {key}"
            )));
        }
        if !key.eq_ignore_ascii_case("BLOOM_FILTER_COLUMNS") {
            continue;
        }
        let mut ids: Vec<usize> = Vec::new();
        for raw in value.split(',') {
            let name = raw.trim_matches(' ');
            let Some(id) = names.iter().position(|n| n == name) else {
                return Err(Error::Invalid(format!(
                    "Column {name} not found in table {table}"
                )));
            };
            ids.push(id);
        }
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            if !supports_bloom_filter(&types[id]) {
                return Err(Error::Invalid(format!(
                    "Bloom filter can't be created for {} type column {}",
                    describe_type(&types[id]),
                    names[id]
                )));
            }
            flags[id] = true;
        }
    }
    Ok(flags)
}

/// A sparse vector's indices must be `< bound`, non-negative and distinct.
pub(crate) fn validate_sparse_literal(type_text: &str, lit: &str) -> Result<()> {
    let t = lit.trim();
    if !t.starts_with('[') {
        return Ok(());
    }
    let bound = type_dim(type_text).unwrap_or(0);
    // An integer-element sparse column rejects fractional values.
    let up = type_text.to_ascii_uppercase();
    let int_elem = up
        .split('(')
        .nth(1)
        .map(|inner| {
            inner.trim_start().starts_with("INT") || inner.trim_start().starts_with("UINT")
        })
        .unwrap_or(false);
    let inner = t.trim_start_matches('[').trim_end_matches(']');
    let mut seen: Vec<i64> = Vec::new();
    for item in inner.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let idx_txt = item.split(':').next().unwrap_or(item).trim();
        let Ok(i) = idx_txt.parse::<i64>() else {
            return Err(Error::Invalid(format!("invalid sparse index '{idx_txt}'")));
        };
        if i < 0 {
            return Err(Error::Invalid(format!("sparse index {i} is negative")));
        }
        if bound > 0 && i >= bound as i64 {
            return Err(Error::Invalid(format!(
                "sparse index {i} is out of range (bound {bound})"
            )));
        }
        if int_elem {
            if let Some((_, val)) = item.split_once(':') {
                if val.trim().parse::<i64>().is_err() {
                    return Err(Error::Invalid(
                        "parser: sparse value must be an integer".into(),
                    ));
                }
            }
        }
        if seen.contains(&i) {
            return Err(Error::Invalid(format!("duplicate sparse index {i}")));
        }
        seen.push(i);
    }
    Ok(())
}

/// Reconstructs a `Literal` from a stored default's text form.
pub(crate) fn default_literal(s: &str) -> Literal {
    if s.eq_ignore_ascii_case("NULL") {
        Literal::Null
    } else if let Ok(i) = s.parse::<i64>() {
        Literal::Int(i)
    } else if let Ok(f) = s.parse::<f64>() {
        Literal::Float(f)
    } else {
        Literal::Str(s.to_string())
    }
}

/// Aligns INSERT values to the table schema: an explicit column list maps by
/// name; otherwise values are positional. Missing columns take their default.
pub(crate) fn align_insert_rows(
    schema: &[String],
    defaults: &[Option<String>],
    cols: Option<&[String]>,
    rows: &[Vec<Literal>],
) -> Vec<Vec<Literal>> {
    rows.iter()
        .map(|row| match cols {
            Some(names) => {
                let mut out: Vec<Literal> = (0..schema.len())
                    .map(|i| {
                        defaults
                            .get(i)
                            .and_then(|d| d.as_deref())
                            .map(default_literal)
                            .unwrap_or(Literal::Null)
                    })
                    .collect();
                for (name, val) in names.iter().zip(row) {
                    if let Some(i) = schema.iter().position(|c| c == name) {
                        if i < out.len() {
                            out[i] = val.clone();
                        }
                    }
                }
                out
            }
            None => {
                let mut out = row.clone();
                while out.len() < schema.len() {
                    out.push(
                        defaults
                            .get(out.len())
                            .and_then(|d| d.as_deref())
                            .map(default_literal)
                            .unwrap_or(Literal::Null),
                    );
                }
                out
            }
        })
        .collect()
}

/// Converts a projected value to the [`Literal`] the insert path expects for
/// `type_text`. This is the implicit cast `INSERT … SELECT` performs: numeric
/// text becomes a number for a numeric target, while everything stored as a
/// string keeps its text form.
pub(crate) fn literal_from_value(value: &Value, type_text: &str) -> Literal {
    if is_int_type_text(type_text) {
        return match value {
            Value::Int(i) => Literal::Int(*i),
            Value::Float(f) => Literal::Float(*f),
            Value::Bool(b) => Literal::Int(i64::from(*b)),
            Value::Str(s) => match s.trim().parse::<i64>() {
                Ok(i) => Literal::Int(i),
                Err(_) => Literal::Str(s.clone()),
            },
            Value::Embedding { .. } => Literal::Str(value.to_slt_string()),
            Value::Null => Literal::Null,
        };
    }
    if is_float_type(type_text) {
        return match value {
            Value::Int(i) => Literal::Int(*i),
            Value::Float(f) => Literal::Float(*f),
            Value::Bool(b) => Literal::Float(if *b { 1.0 } else { 0.0 }),
            Value::Str(s) => match s.trim().parse::<f64>() {
                Ok(f) => Literal::Float(f),
                Err(_) => Literal::Str(s.clone()),
            },
            Value::Embedding { .. } => Literal::Str(value.to_slt_string()),
            Value::Null => Literal::Null,
        };
    }
    if is_bool_type_text(type_text) {
        return match value {
            Value::Bool(b) => Literal::Str(b.to_string()),
            Value::Int(i) => Literal::Str((*i != 0).to_string()),
            Value::Str(s) => Literal::Str(s.clone()),
            Value::Float(f) => Literal::Str((*f != 0.0).to_string()),
            Value::Embedding { .. } => Literal::Str(value.to_slt_string()),
            Value::Null => Literal::Null,
        };
    }
    match value {
        Value::Int(i) => Literal::Str(i.to_string()),
        Value::Float(f) => Literal::Str(f.to_string()),
        Value::Bool(b) => Literal::Str(b.to_string()),
        Value::Str(s) => Literal::Str(s.clone()),
        Value::Embedding { .. } => Literal::Str(value.to_slt_string()),
        Value::Null => Literal::Null,
    }
}

/// The SQL text carried by a parser-produced `SUBQUERY` pseudo-function.
pub(crate) fn subquery_sql_arg(args: &[ExprAst]) -> Result<&str> {
    match args.first() {
        Some(ExprAst::Literal(Literal::Str(sql))) => Ok(sql.as_str()),
        _ => Err(Error::Invalid("malformed subquery expression".into())),
    }
}

/// The SQL text of the subquery nested in `EXISTS(SUBQUERY(sql))`.
pub(crate) fn exists_subquery_sql(args: &[ExprAst]) -> Result<&str> {
    match args.first() {
        Some(ExprAst::Func { name, args }) if name.eq_ignore_ascii_case("SUBQUERY") => {
            subquery_sql_arg(args)
        }
        _ => Err(Error::Invalid("malformed EXISTS subquery".into())),
    }
}

/// A boolean-valued expression, used to splice `EXISTS` into an `ExprAst`
/// (`Literal` has no boolean variant; the reference AST encodes booleans as
/// `true`/`false` strings, which cannot feed `WHERE`).
pub(crate) fn boolean_expr(value: bool) -> ExprAst {
    ExprAst::Cmp(
        Box::new(ExprAst::Literal(Literal::Int(1))),
        CmpOp::Eq,
        Box::new(ExprAst::Literal(Literal::Int(if value { 1 } else { 0 }))),
    )
}

pub(crate) fn substitute_outer_row(
    sql: &str,
    columns: &[(String, usize)],
    row: &[Value],
    outer_table: &str,
) -> String {
    let sql = collapse_dots(sql);
    // A single-table subquery's column may be qualified with its own table,
    // which the binder resolves through the fully-qualified one; drop *that*
    // qualifier. A join keeps them, since they disambiguate. A qualifier that
    // names neither the enclosing relation nor the inner table is left alone:
    // dropping it would silently read the inner column instead.
    let inner_table = inner_table_of(&sql);
    let strip_inner = !sql.to_ascii_uppercase().contains(" JOIN ");
    let mut out = String::with_capacity(sql.len() + 16);
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            // Copy the quoted run verbatim.
            out.push(c);
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == '\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c.is_alphanumeric() || c == '_' || c == '.' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            let token: String = chars[start..i].iter().collect();
            match outer_column_value(&token, columns, row, outer_table) {
                Some(text) => out.push_str(&text),
                None if strip_inner
                    && token.matches('.').count() == 1
                    && inner_table
                        .as_deref()
                        .is_some_and(|table| qualifier_matches(&token, table)) =>
                {
                    out.push_str(token.rsplit_once('.').map(|(_, c)| c).unwrap_or(&token))
                }
                None => out.push_str(&token),
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

pub(crate) fn outer_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => {
            // A float must stay a float: `-0` or `2` would re-parse as an int.
            let text = format!("{f:?}");
            if text.contains(['.', 'e', 'E']) {
                text
            } else {
                format!("{text}.0")
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Str(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Embedding { .. } => format!("'{}'", value.to_slt_string().replace('\'', "''")),
    }
}

/// The table a single-table subquery reads (the first `FROM <ident>`), for the
/// qualifier comparison in [`substitute_outer_row`].
pub(crate) fn inner_table_of(sql: &str) -> Option<String> {
    let upper = sql.to_ascii_uppercase();
    let at = upper.find("FROM ")? + "FROM ".len();
    let rest = &sql[at..];
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .unwrap_or(rest.len());
    let table = &rest[..end];
    if table.is_empty() {
        None
    } else {
        Some(table.to_string())
    }
}

/// Whether `qualified` (`t.c`) is qualified with `table` (`t`, `db.t`, or
/// `db . t` before `collapse_dots`).
pub(crate) fn qualifier_matches(qualified: &str, table: &str) -> bool {
    let Some((qualifier, _)) = qualified.rsplit_once('.') else {
        return false;
    };
    qualifier.eq_ignore_ascii_case(table)
        || qualifier.eq_ignore_ascii_case(table.rsplit('.').next().unwrap_or(table))
}

/// Closes the spaces a nested query's text may carry around a qualifier dot
/// (`t . c` -> `t.c`) without touching a quoted string.
pub(crate) fn collapse_dots(sql: &str) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\'' {
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == '\'' && out.len() > 1 && out[out.len() - 2] != '\\' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if chars[i] == '.' {
            while out.last() == Some(&' ') {
                out.pop();
            }
            out.push('.');
            i += 1;
            while i < chars.len() && chars[i] == ' ' {
                i += 1;
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.into_iter().collect()
}

pub(crate) fn outer_column_value(
    token: &str,
    columns: &[(String, usize)],
    row: &[Value],
    outer_table: &str,
) -> Option<String> {
    let bare = match token.rsplit_once('.') {
        Some((qualifier, column)) => {
            // The outer table is fully qualified (`db.table`) while the query
            // may name it bare; either spelling identifies the same table.
            let bare_table = outer_table.rsplit('.').next().unwrap_or(outer_table);
            if !qualifier.eq_ignore_ascii_case(outer_table)
                && !qualifier.eq_ignore_ascii_case(bare_table)
            {
                return None;
            }
            column
        }
        None => token,
    };
    // Only the columns the binder reported as correlated: a bare name that the
    // inner table also has belongs to the inner query.
    let (_, index) = columns
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(bare))?;
    row.get(*index).map(outer_literal)
}

pub(crate) fn value_to_literal(value: Value) -> Literal {
    match value {
        Value::Int(i) => Literal::Int(i),
        Value::Float(f) => Literal::Float(f),
        Value::Str(s) => Literal::Str(s),
        Value::Bool(b) => Literal::Str(if b { "true" } else { "false" }.into()),
        Value::Embedding { .. } => Literal::Str(value.to_slt_string()),
        Value::Null => Literal::Null,
    }
}

/// True when a `SEARCH MATCH` clause still carries an unresolved subquery in
/// one of its argument lists or its in-parenthesis filter. The search path
/// compiles those directly, without going through the planner.
pub(crate) fn search_has_subquery(search: &SearchClause) -> bool {
    search.matches.iter().any(|m| {
        m.args.iter().any(ExprAst::contains_subquery)
            || m.filter.as_ref().is_some_and(Predicate::contains_subquery)
    })
}

pub(crate) fn parse_value(cell: &str) -> Value {
    if let Ok(i) = cell.parse::<i64>() {
        Value::Int(i)
    } else if let Ok(f) = cell.parse::<f64>() {
        Value::Float(f)
    } else if cell.eq_ignore_ascii_case("null") {
        Value::Null
    } else if cell.eq_ignore_ascii_case("true") {
        Value::Bool(true)
    } else if cell.eq_ignore_ascii_case("false") {
        Value::Bool(false)
    } else {
        Value::Str(cell.to_string())
    }
}

impl std::hash::Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        // Only `u64` keys are used; keep the trait implementation total.
        let mut h = 0xcbf29ce484222325u64;
        for b in bytes {
            h = (h ^ u64::from(*b)).wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }

    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, tail) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.add(u64::from_le_bytes(*chunk));
        }
        if !tail.is_empty() {
            let mut last = [0u8; 8];
            last[..tail.len()].copy_from_slice(tail);
            self.add(u64::from_le_bytes(last));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
}

/// One ascending posting source of a term: a slice of the in-memory tail, a
/// spilled run, or one sealed segment's DocListReader.
///
/// The cursors drive these directly: nothing is materialised, so a query pays
/// for the documents it actually visits instead of O(df) per term. An enum
/// rather than a trait object because doc()/tf()/len() run once per visited
/// document inside the block-max WAND loop, where the indirect call was a
/// measurable share of the work.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Source<'a> {
    /// The unsealed segment's memory tail: (row, tf, positions) plus the
    /// document-length map.
    Mem {
        list: &'a [(u64, u32, u32, u32)],
        /// The term's position arena (see TermPostings).
        pos: &'a [u32],
        lens: &'a DocLenMap,
        at: usize,
        /// The rows the tail covers, for the concat test.
        range: (u64, u64),
    },
    /// A list the caller owns: the query-syntax path's bmw_search, and the
    /// tests. The arena holds the token offsets when the caller has them.
    Owned {
        list: Vec<(u64, u32, u32)>,
        pos: PosArena,
        at: usize,
    },
    /// A sealed segment or a spilled run: the reference's DocListReader,
    /// decoding one 128-document mini-block at a time from the mmap.
    Segment(storage::invertedindex::disk_segment_reader::TermDocCursor<'a>),
}

impl<'a> Source<'a> {
    /// The current posting in one dispatch: row, term frequency and document
    /// length. doc/tf/len each re-match the enum, and the segment's tf and len
    /// each re-run its ensure.
    pub(crate) fn posting(&mut self) -> Option<(u64, u32, u32)> {
        match self {
            Source::Mem { list, lens, at, .. } => list
                .get(*at)
                .map(|p| (p.0, p.1, lens.get(&p.0).copied().unwrap_or(1))),
            Source::Owned { list, at, .. } => list.get(*at).map(|p| (p.0, p.1, p.2)),
            Source::Segment(cur) => cur.posting(),
        }
    }

    pub(crate) fn doc(&mut self) -> Option<u64> {
        match self {
            Source::Mem { list, at, .. } => list.get(*at).map(|p| p.0),
            Source::Owned { list, at, .. } => list.get(*at).map(|p| p.0),
            Source::Segment(cur) => cur.doc(),
        }
    }

    pub(crate) fn tf(&mut self) -> u32 {
        match self {
            Source::Mem { list, at, .. } => list.get(*at).map(|p| p.1).unwrap_or(0),
            Source::Owned { list, at, .. } => list.get(*at).map(|p| p.1).unwrap_or(0),
            Source::Segment(cur) => cur.tf(),
        }
    }

    /// The current document's length (BM25 dl).
    pub(crate) fn len(&mut self) -> u32 {
        match self {
            Source::Mem { list, lens, at, .. } => list
                .get(*at)
                .and_then(|p| lens.get(&p.0).copied())
                .unwrap_or(1),
            Source::Owned { list, at, .. } => list.get(*at).map(|p| p.2).unwrap_or(1),
            Source::Segment(cur) => cur.len(),
        }
    }

    pub(crate) fn positions(&mut self) -> &[u32] {
        match self {
            Source::Mem { list, pos, at, .. } => match list.get(*at) {
                Some((_, _, start, count)) => pos
                    .get(*start as usize..(*start + *count) as usize)
                    .unwrap_or(&[]),
                None => &[],
            },
            Source::Owned { pos, at, .. } => pos.get(*at),
            Source::Segment(cur) => cur.positions(),
        }
    }

    /// Appends up to `max` postings the caller's block can hold, stopping at
    /// `until` (the block's last row id). Returns `(taken, exhausted)`:
    ///
    /// * `taken` is how many postings were appended (`0` is normal when the
    ///   cursor's decoded mini-block lies entirely beyond `until` - the caller
    ///   will ask again for the next block, with a larger `until`).
    /// * `exhausted` is true only when this source has no posting left at all,
    ///   which is the single case where a concatenation may move to its next
    ///   source. Conflating it with `taken == 0` dropped every posting of a
    ///   source whose first block started after the caller's block end - a term
    ///   silently vanishing from a document's score depending on `topn`.
    pub(crate) fn extend_block(
        &mut self,
        docs: &mut Vec<u64>,
        tfs: &mut Vec<u32>,
        lens: &mut Vec<u32>,
        max: usize,
        until: u64,
    ) -> (usize, bool) {
        if let Source::Segment(cur) = self {
            // A block the cursor has not decoded yet has to be loaded first;
            // block() only reports what is already there.
            if cur.doc().is_none() {
                return (0, true);
            }
            let Some((rows, tfs_at, _)) = cur.block() else {
                return (0, true);
            };
            let n = rows
                .iter()
                .position(|row| *row > until)
                .unwrap_or(rows.len())
                .min(max);
            if n == 0 {
                // The whole decoded block is past `until`. Keep the position so
                // the next call can hand these postings out; the source is not
                // exhausted.
                return (0, false);
            }
            docs.extend_from_slice(&rows[..n]);
            tfs.extend_from_slice(&tfs_at[..n]);
            lens.reserve(n);
            for i in 0..n {
                lens.push(cur.doc_len_at(i));
            }
            cur.skip(n);
            // Do not eagerly decode the next block via `cur.doc()`: if the
            // caller hops past it with `skip_block_shallow`, decoding it here
            // would be wasted work.
            let ended = cur.is_exhausted();
            return (n, ended);
        }
        let mut n = 0;
        while n < max {
            let Some((doc, tf, len)) = self.posting() else {
                return (n, true);
            };
            if doc > until {
                break;
            }
            docs.push(doc);
            tfs.push(tf);
            lens.push(len);
            self.advance(doc + 1);
            n += 1;
        }
        if n == max {
            // `max` bounded the call, not the source.
            return (n, false);
        }
        (n, self.doc().is_none())
    }

    pub(crate) fn disable_positions(&mut self) {
        if let Source::Segment(cur) = self {
            cur.disable_positions();
        }
    }

    pub(crate) fn advance(&mut self, target: u64) {
        match self {
            Source::Mem { list, at, .. } => {
                while *at < list.len() && list[*at].0 < target {
                    *at += 1;
                }
            }
            Source::Owned { list, at, .. } => {
                while *at < list.len() && list[*at].0 < target {
                    *at += 1;
                }
            }
            Source::Segment(cur) => cur.advance(target),
        }
    }

    /// `NextShallow` for one source: move the block cursor to the block holding
    /// `target` without decoding it. `Some(true)` moved, `Some(false)` could not
    /// (needs the in-block walk), `None` exhausted.
    pub(crate) fn skip_block_shallow(&mut self, target: u64) -> Option<bool> {
        match self {
            Source::Segment(cur) => cur.skip_block_shallow(target),
            Source::Mem { .. } | Source::Owned { .. } => Some(false),
        }
    }

    /// `BlockLastDocID()` from the skip list, without decoding the block.
    pub(crate) fn block_last_shallow(&mut self) -> Option<u64> {
        match self {
            Source::Segment(cur) => cur.block_last_only(),
            Source::Mem { .. } | Source::Owned { .. } => None,
        }
    }

    /// `GetBlockMaxInfo()` from the skip list, without decoding the block.
    pub(crate) fn block_max_shallow(&mut self) -> Option<(u32, u16)> {
        match self {
            Source::Segment(cur) => cur.block_max_only(),
            Source::Mem { .. } | Source::Owned { .. } => None,
        }
    }

    /// The row range this source covers: sealed segments and the memory tail
    /// know it, which is what the concat path needs.
    pub(crate) fn range(&self) -> Option<(u64, u64)> {
        match self {
            Source::Mem { range, .. } => Some(*range),
            Source::Owned { list, .. } => Some((list.first()?.0, list.last()?.0)),
            Source::Segment(cur) => cur.reader().row_range(),
        }
    }

    pub(crate) fn df(&self) -> usize {
        match self {
            Source::Mem { list, .. } => list.len(),
            Source::Owned { list, .. } => list.len(),
            Source::Segment(cur) => cur.df(),
        }
    }

    /// The bound of the block the source is inside, **as the writer stored it**:
    /// `(last row of the block, largest tf, ceil(tf / doc_len) * u16::MAX)`.
    ///
    /// A sealed segment or a spilled run reads it from the doc skip list
    /// (`PostingIterator::GetBlockMaxInfo` over `SkipListReader::GetBlockMaxInfo`);
    /// the memory tail computes it over the 128-posting run the current row
    /// belongs to, which is what the reference's `InMemDocListDecoder` does.
    /// `None` when the source has no posting left or the list has no skip item
    /// (shorter than one block) - the caller then falls back to computing the
    /// bound from the decoded postings.
    pub(crate) fn block_stats(&mut self) -> Option<(u64, u32, u16)> {
        match self {
            Source::Segment(cur) => {
                cur.doc()?;
                let last_row = cur.block_rows().and_then(|rows| rows.last().copied())?;
                let (max_tf, pct) = cur.block_max()?;
                Some((last_row, max_tf, pct))
            }
            Source::Mem { list, lens, at, .. } => {
                // Blocks start at the list's head, 128 postings each, exactly the
                // reference's `MAX_DOC_PER_RECORD` runs (`doc_list_encoder`).
                let block = WAND_BLOCK;
                let start = *at / block * block;
                let end = (start + block).min(list.len());
                let slice = list.get(start..end)?;
                let mut max_tf = 0u32;
                let mut best_pct = 0u16;
                for (row, tf, _, _) in slice {
                    max_tf = max_tf.max(*tf);
                    let len = lens.get(row).copied().unwrap_or(1).max(1);
                    let pct = (f64::from(*tf) / f64::from(len) * f64::from(u16::MAX)).ceil() as u16;
                    best_pct = best_pct.max(pct.max(1));
                }
                Some((slice.last()?.0, max_tf, best_pct))
            }
            Source::Owned { list, at, .. } => {
                let block = WAND_BLOCK;
                let start = *at / block * block;
                let end = (start + block).min(list.len());
                let slice = list.get(start..end)?;
                let mut max_tf = 0u32;
                let mut best_pct = 0u16;
                for (_, tf, len) in slice {
                    max_tf = max_tf.max(*tf);
                    let pct = (f64::from(*tf) / f64::from((*len).max(1)) * f64::from(u16::MAX))
                        .ceil() as u16;
                    best_pct = best_pct.max(pct.max(1));
                }
                Some((slice.last()?.0, max_tf, best_pct))
            }
        }
    }
}

/// One term's postings across every source, merged ascending by row id with the
/// newest copy of a row winning (PostingIterator over the reference's
/// segments).
///
/// cur is the smallest document the sources are on; it is not consumed until
/// the caller asks for the next one, so positions() still belongs to it.
/// The order in which the sources can simply be concatenated: every source
/// must know its row range and no two ranges may overlap. Returns the
/// permutation, or None when a real merge is needed.
pub(crate) fn concat_order(sources: &[Source<'_>]) -> Option<Vec<usize>> {
    if sources.len() < 2 {
        return None;
    }
    let mut ranges: Vec<(usize, (u64, u64))> = Vec::with_capacity(sources.len());
    for (i, source) in sources.iter().enumerate() {
        ranges.push((i, source.range()?));
    }
    ranges.sort_by_key(|(_, (lo, _))| *lo);
    for pair in ranges.windows(2) {
        if pair[0].1 .1 >= pair[1].1 .0 {
            return None;
        }
    }
    Some(ranges.into_iter().map(|(i, _)| i).collect())
}

/// Reorders the sources into the given permutation.
pub(crate) fn reorder<T>(items: Vec<T>, order: &[usize]) -> Vec<T> {
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    order
        .iter()
        .map(|i| slots[*i].take().expect("a permutation of the sources"))
        .collect()
}

pub(crate) struct MergeCursor<'a> {
    pub(crate) sources: Vec<Source<'a>>,
    /// Row ids that must not be returned by any source: a re-indexed row's old
    /// copy, or an id a compaction renumbered.
    pub(crate) overridden: Option<&'a crate::engine::text_index::IdSet>,
    /// (row, tf, length, winning source)
    pub(crate) cur: Option<(u64, u32, u32, usize)>,
    /// The smallest document still has to be recomputed (a source moved).
    pub(crate) dirty: bool,
    /// Exactly one source and no stale copy to filter: forward every accessor
    /// to it instead of running the k-way merge.
    pub(crate) single: bool,
    /// The sources cover disjoint, ascending row ranges, so the merged list is
    /// their concatenation: next walks them in order and no comparison runs
    /// per posting (the common case after a table has sealed a few segments).
    pub(crate) concat: bool,
    /// Index of the source the concat path is reading.
    pub(crate) next: usize,
    /// The document doc() last returned (the concat path caches it).
    pub(crate) cached: Option<u64>,
    pub(crate) df: usize,
}

impl<'a> MergeCursor<'a> {
    pub(crate) fn new(
        sources: Vec<Source<'a>>,
        _segment_from: usize,
        overridden: Option<&'a crate::engine::text_index::IdSet>,
    ) -> Self {
        let df = sources.iter().map(|s| s.df()).sum();
        // `overridden` is filtered on every source (`settle`), so a single source
        // is only a straight pass-through when there is nothing to drop.
        let no_stale = overridden.is_none_or(|o| o.is_empty());
        let single = sources.len() == 1 && no_stale;
        // Ranges that do not overlap make the merge a concatenation. A stale
        // copy (an overridden row) spans ranges, so it rules the path out.
        let (sources, concat) = match (single || !no_stale, concat_order(&sources)) {
            (false, Some(order)) => (reorder(sources, &order), true),
            _ => (sources, false),
        };
        let mut cursor = Self {
            sources,
            overridden,
            cur: None,
            dirty: true,
            single,
            concat,
            next: 0,
            cached: None,
            df,
        };
        if concat {
            cursor.cached = cursor.pull_concat();
        } else {
            cursor.settle();
        }
        cursor
    }

    /// Pulls the next document from the concatenation of the sources: walk the
    /// current source, and move to the next one when it runs out.
    pub(crate) fn pull_concat(&mut self) -> Option<u64> {
        loop {
            if let Some(doc) = self.sources[self.next].doc() {
                return Some(doc);
            }
            if self.next + 1 >= self.sources.len() {
                return None;
            }
            self.next += 1;
        }
    }

    /// Documents containing the term (the reference's doc_freq).
    pub(crate) fn df(&self) -> usize {
        self.df
    }

    /// Recomputes the smallest current document, dropping stale sealed copies.
    pub(crate) fn settle(&mut self) {
        if self.single || !self.dirty {
            return;
        }
        loop {
            let mut best: Option<(usize, u64, u32, u32)> = None;
            for (i, src) in self.sources.iter_mut().enumerate() {
                let Some(doc) = src.doc() else { continue };
                if best.is_none_or(|(_, bd, _, _)| doc < bd) {
                    best = Some((i, doc, src.tf(), src.len()));
                }
            }
            let Some((winner, doc, tf, len)) = best else {
                self.cur = None;
                self.dirty = false;
                return;
            };
            // Checked for every source, not only the sealed ones: a compaction
            // renumbers rows that its merge already sealed, so the stale copy of
            // such a posting can still sit in the memory tail or a spilled run
            // The row id is not a `DELETE`, so the
            // tombstone set does not cover it.
            if self.overridden.is_some_and(|o| o.contains(&doc)) {
                self.sources[winner].advance(doc + 1);
                continue;
            }
            self.cur = Some((doc, tf, len, winner));
            self.dirty = false;
            return;
        }
    }

    /// Appends postings to the caller's block up to the block's last row id
    /// (`until`), one call per source instead of one per posting. Returns false
    /// when the cursor has nothing left for this block.
    pub(crate) fn extend_block(
        &mut self,
        docs: &mut Vec<u64>,
        tfs: &mut Vec<u32>,
        lens: &mut Vec<u32>,
        max: usize,
        until: u64,
    ) -> bool {
        if self.single {
            let (n, _) = self.sources[0].extend_block(docs, tfs, lens, max, until);
            return n > 0;
        }
        if self.concat {
            let mut filled = 0;
            while filled < max {
                if self.cached.is_none() {
                    self.cached = self.pull_concat();
                }
                match self.cached {
                    None => break,
                    // The block ends before the next source's range.
                    Some(doc) if doc > until => break,
                    Some(_) => {}
                }
                let (n, exhausted) =
                    self.sources[self.next].extend_block(docs, tfs, lens, max - filled, until);
                if n == 0 && exhausted {
                    // This source ran out: move to the next one.
                    self.cached = None;
                    if self.next + 1 >= self.sources.len() {
                        break;
                    }
                    self.next += 1;
                    continue;
                }
                if n == 0 {
                    // The decoded block lies past `until`: stop here, the caller
                    // refills with the next block's bound. Moving to the next
                    // source would drop the rest of this one.
                    break;
                }
                filled += n;
            }
            // The block holds these postings now: the merge's current document
            // is the next one, not the one the cache still names.
            self.cached = None;
            return filled > 0;
        }
        let mut n = 0;
        while n < max {
            let Some((doc, tf, len)) = self.posting() else {
                break;
            };
            if doc > until {
                break;
            }
            docs.push(doc);
            tfs.push(tf);
            lens.push(len);
            self.advance(doc + 1);
            n += 1;
        }
        n > 0
    }

    /// The bound of the block the merged cursor is inside: the smallest of the
    /// sources' block ends, with the largest tf / ratio among the sources that
    /// still cover it. That is the reference's `MultiPostingDecoder`
    /// `GetBlockLastDocID` / `GetBlockMaxInfo` pair - a bound may never claim
    /// more documents than the earliest source's block ends at.
    ///
    /// `None` when any live source has no stored bound (a list shorter than one
    /// block) or when nothing is left: the caller recomputes from the postings.
    pub(crate) fn block_stats(&mut self) -> Option<(u64, u32, u16)> {
        if self.single {
            return self.sources[0].block_stats();
        }
        if self.concat {
            return self.sources[self.next].block_stats();
        }
        let mut stats: Vec<(u64, u32, u16)> = Vec::with_capacity(self.sources.len());
        for source in &mut self.sources {
            if source.doc().is_none() {
                continue;
            }
            stats.push(source.block_stats()?);
        }
        let last = stats.iter().map(|s| s.0).min()?;
        let max_tf = stats.iter().filter(|s| s.0 >= last).map(|s| s.1).max()?;
        let pct = stats.iter().filter(|s| s.0 >= last).map(|s| s.2).max()?;
        Some((last, max_tf, pct))
    }

    /// The current posting (row, tf, document length) in one call. The single
    /// source path - a term whose postings all live in one chunk or in the
    /// memory tail - goes straight to it, with no merge state and no per-field
    /// dispatch.
    pub(crate) fn posting(&mut self) -> Option<(u64, u32, u32)> {
        if self.single {
            return self.sources[0].posting();
        }
        if self.concat {
            if self.cached.is_none() {
                self.cached = self.pull_concat();
            }
            return self.sources[self.next].posting();
        }
        self.settle();
        self.cur.map(|(doc, tf, len, _)| (doc, tf, len))
    }

    /// The current document (None once every source is exhausted).
    pub(crate) fn doc(&mut self) -> Option<u64> {
        if self.single {
            return self.sources[0].doc();
        }
        if self.concat {
            if self.cached.is_none() {
                self.cached = self.pull_concat();
            }
            return self.cached;
        }
        self.settle();
        self.cur.map(|c| c.0)
    }

    /// The current document's term frequency.
    pub(crate) fn tf(&mut self) -> u32 {
        if self.single {
            return self.sources[0].tf();
        }
        if self.concat {
            let _ = self.doc();
            return self.sources[self.next].tf();
        }
        self.settle();
        self.cur.map(|c| c.1).unwrap_or(0)
    }

    /// The current document's token offsets.
    pub(crate) fn positions(&mut self) -> &[u32] {
        if self.single {
            return self.sources[0].positions();
        }
        if self.concat {
            let _ = self.doc();
            return self.sources[self.next].positions();
        }
        self.settle();
        match self.cur {
            Some((_, _, _, winner)) => self.sources[winner].positions(),
            None => &[],
        }
    }

    /// SeekDoc: position on the first document >= target.
    pub(crate) fn advance(&mut self, target: u64) {
        if self.single {
            self.sources[0].advance(target);
            return;
        }
        if self.concat {
            self.cached = None;
            // A source whose last row is behind the target cannot contribute:
            // step over it whole.
            while self.next + 1 < self.sources.len()
                && self.sources[self.next]
                    .range()
                    .is_some_and(|(_, hi)| hi < target)
            {
                self.next += 1;
            }
            self.sources[self.next].advance(target);
            return;
        }
        self.dirty = true;
        for src in &mut self.sources {
            if src.doc().is_some_and(|doc| doc < target) {
                src.advance(target);
            }
        }
        self.settle();
    }

    /// `NextShallow`: move to the block holding `target` through the skip list
    /// alone. Only the shapes where "positioned but undecoded" is meaningful
    /// take it - one sealed segment, or the concatenation of disjoint segments.
    ///
    /// `Some(true)` moved, `Some(false)` cannot hop (a memory tail, a spilled
    /// run, or a target inside the current block), `None` exhausted.
    pub(crate) fn skip_block_shallow(&mut self, target: u64) -> Option<bool> {
        let moved = if self.single {
            self.sources[0].skip_block_shallow(target)
        } else if self.concat {
            while self.next + 1 < self.sources.len()
                && self.sources[self.next]
                    .range()
                    .is_some_and(|(_, hi)| hi < target)
            {
                self.next += 1;
            }
            loop {
                match self.sources[self.next].skip_block_shallow(target) {
                    Some(true) => break Some(true),
                    Some(false) => break Some(false),
                    None if self.next + 1 < self.sources.len() => {
                        self.next += 1;
                    }
                    None => break None,
                }
            }
        } else {
            return Some(false);
        };
        if moved.is_some() {
            // The merge's cached document and its `(row, tf, len, source)` belong
            // to the block the hop left. Keeping either would let the next
            // `advance` report a stale row for a block nobody decoded.
            self.cur = None;
            self.cached = None;
            self.dirty = true;
        }
        moved
    }

    /// `BlockLastDocID()` of the block this merge is positioned on, from the
    /// skip list. `None` when the shape cannot answer or the source is done.
    pub(crate) fn block_last_shallow(&mut self) -> Option<u64> {
        if self.single {
            return self.sources[0].block_last_shallow();
        }
        if self.concat {
            return self.sources[self.next].block_last_shallow();
        }
        None
    }

    /// `GetBlockMaxInfo()` of the block this merge is positioned on.
    pub(crate) fn block_max_shallow(&mut self) -> Option<(u32, u16)> {
        if self.single {
            return self.sources[0].block_max_shallow();
        }
        if self.concat {
            return self.sources[self.next].block_max_shallow();
        }
        None
    }
}

/// The interface BlockMaxWandIterator drives: a unit is a term or a phrase, and
/// either way it can say which block it is on and what that block's largest
/// tf / tf-length ratio is.
#[allow(clippy::large_enum_variant)] // one per query term, built once and kept on the stack
pub(crate) enum WandStream<'a> {
    Term(TermStream<'a>),
    Phrase(PhraseCursor<'a>),
}

impl<'a> WandStream<'a> {
    /// Documents this unit can match (the reference's doc_freq); a phrase can
    /// match no more often than its rarest term.
    pub(crate) fn df(&self) -> u64 {
        match self {
            WandStream::Term(s) => s.df() as u64,
            WandStream::Phrase(s) => s.children.iter().map(|c| c.df() as u64).min().unwrap_or(0),
        }
    }

    #[inline(always)]
    pub(crate) fn doc(&mut self) -> Option<u64> {
        match self {
            WandStream::Term(s) => s.doc(),
            WandStream::Phrase(s) => s.doc(),
        }
    }

    /// The unit's frequency: an integer for a term, fractional for a sloppy
    /// phrase. Both are `float` in the reference (`PhraseDocIterator::tf_` is
    /// `float`), so the value is `f32` - see [`crate::Bm25Ranker`] for why the
    /// whole BM25 chain stays single precision.
    pub(crate) fn tf(&mut self) -> f32 {
        match self {
            WandStream::Term(s) => s.tf() as f32,
            WandStream::Phrase(s) => s.tf(),
        }
    }

    /// The current document's length (BM25 dl).
    pub(crate) fn len(&mut self) -> u32 {
        match self {
            WandStream::Term(s) => s.len(),
            WandStream::Phrase(s) => s.len(),
        }
    }

    /// NextShallow: reposition at document level without resolving the unit.
    /// A term has nothing to defer.
    #[inline(always)]
    pub(crate) fn seek_block(&mut self, target: u64) {
        match self {
            WandStream::Term(s) => s.advance(target),
            WandStream::Phrase(s) => s.seek_block(target),
        }
    }

    /// `NextShallow` as far as the skip list alone can take it. A phrase has no
    /// skip list of its own (its children do), so it reports "cannot hop" and
    /// the caller repositions at document level.
    pub(crate) fn skip_block_shallow(&mut self, target: u64) -> Option<bool> {
        match self {
            WandStream::Term(s) => s.skip_block_shallow(target),
            WandStream::Phrase(_) => Some(false),
        }
    }

    /// `BlockLastDocID()` from the skip list, without decoding the block.
    pub(crate) fn block_last_shallow(&mut self) -> Option<u64> {
        match self {
            WandStream::Term(s) => s.block_last_shallow(),
            WandStream::Phrase(_) => None,
        }
    }

    /// `GetBlockMaxInfo()` from the skip list, without decoding the block.
    pub(crate) fn block_max_shallow(&mut self) -> Option<(u32, u16)> {
        match self {
            WandStream::Term(s) => s.block_max_shallow(),
            WandStream::Phrase(_) => None,
        }
    }

    /// Identity of the block the cursor is on (a BlockMaxBM25Score cache key).
    #[inline(always)]
    pub(crate) fn block_id(&mut self) -> u64 {
        match self {
            WandStream::Term(s) => s.block_id(),
            WandStream::Phrase(s) => s.block_id(),
        }
    }

    /// (last document of the block, largest tf, tf/doc-length ratio *
    /// `u16::MAX`), from the writer's stored block bounds.
    #[inline(always)]
    pub(crate) fn block_stats(&mut self) -> (u64, f64, u16) {
        match self {
            WandStream::Term(s) => s.block_stats(),
            WandStream::Phrase(s) => s.block_stats(),
        }
    }
}

/// One query term's postings as the block-max WAND cursor sees them: a
/// MergeCursor plus the current 128-posting block. Blocks are aligned from the
/// start of the list, exactly like the reference's MAX_DOC_PER_RECORD runs, so
/// a block bound stays valid while the cursor walks inside it.
pub(crate) struct TermStream<'a> {
    pub(crate) merge: MergeCursor<'a>,
    /// The block, column-major: only the three fields a posting needs.
    pub(crate) docs: Vec<u64>,
    pub(crate) tfs: Vec<u32>,
    pub(crate) lens: Vec<u32>,
    pub(crate) at: usize,
    pub(crate) block_id: u64,
    pub(crate) loaded: bool,
    /// The block's bound as the source stored it (`block_max_tf` /
    /// `block_max_percentage` from the doc skip list, or the memory tail's
    /// equivalent): `(last row, max tf, ratio * u16::MAX)`. `None` for a list
    /// without a skip item, where the bound is computed from the postings.
    pub(crate) stored: Option<(u64, u32, u16)>,
    /// The block's largest tf and tf/doc-length ratio, computed on the first
    /// block_stats() call (a block the WAND never bounds never pays for it).
    pub(crate) last: u64,
    pub(crate) stats_ready: bool,
    pub(crate) max_tf: f64,
    pub(crate) max_pct: f64,
    /// Keep each posting's token offsets (phrase children need them).
    pub(crate) capture: bool,
    pub(crate) pos: PosArena,
    /// `pos` is not used for this block: the offsets come straight from the
    /// sealed segment's cursor in `merge.sources[lazy_source]`, which is kept
    /// at the block's first document. A phrase child reads the offsets of the
    /// documents it actually verifies, so the block is no longer materialised
    /// for every posting it holds.
    pub(crate) pos_direct: bool,
    /// When `Some(src_idx)`, `tfs` and `lens` are not copied into `TermStream`;
    /// instead `tf()` / `len()` read lazily from `merge.sources[src_idx]`
    /// (`Source::Segment`) at `seg_base + self.at`.
    pub(crate) lazy_source: Option<usize>,
    pub(crate) seg_base: usize,
    /// Token offsets rebuilt for this stream (test only): the eager capture
    /// path pays one rebuild per posting of a block, the direct path only for
    /// the documents a verification asks about.
    #[cfg(test)]
    pub(crate) offsets_built: usize,
    /// Blocks loaded through [`Self::try_load_direct`] (test only), so a test
    /// can tell "no offsets were built" apart from "the direct path never ran".
    #[cfg(test)]
    pub(crate) direct_blocks: usize,
}

/// The number of postings a block-max bound covers (MAX_DOC_PER_RECORD, the
/// same 128 crate::wand uses).
pub(crate) const WAND_BLOCK: usize = 128;

pub(crate) fn take_decode_stats() -> (u64, u64) {
    DECODE_STATS.with(|c| c.replace((0, 0)))
}

impl<'a> TermStream<'a> {
    pub(crate) fn new(merge: MergeCursor<'a>) -> Self {
        Self::with_positions(merge, false)
    }

    pub(crate) fn with_positions(mut merge: MergeCursor<'a>, capture: bool) -> Self {
        if !capture {
            for src in &mut merge.sources {
                src.disable_positions();
            }
        }
        Self {
            merge,
            docs: Vec::new(),
            tfs: Vec::new(),
            lens: Vec::new(),
            at: 0,
            block_id: 0,
            loaded: false,
            stored: None,
            last: u64::MAX,
            stats_ready: false,
            max_tf: 0.0,
            max_pct: 0.0,
            capture,
            pos: PosArena::default(),
            pos_direct: false,
            lazy_source: None,
            seg_base: 0,
            #[cfg(test)]
            offsets_built: 0,
            #[cfg(test)]
            direct_blocks: 0,
        }
    }

    /// A stream over a list the caller owns (the query-syntax path): rows,
    /// term frequencies and lengths.
    pub(crate) fn from_owned(list: Vec<(u64, u32, u32)>) -> Self {
        Self::new(MergeCursor::new(
            vec![Source::Owned {
                list,
                pos: PosArena::default(),
                at: 0,
            }],
            1,
            None,
        ))
    }

    /// A stream over one materialised list and its lengths (tests).
    #[cfg(test)]
    pub(crate) fn from_slice(list: &'a [(u64, u32)], lens: &'a [(u64, u32)]) -> Self {
        let owned: Vec<(u64, u32, u32)> = list
            .iter()
            .map(|(doc, tf)| {
                let len = lens
                    .iter()
                    .find(|(d, _)| d == doc)
                    .map(|(_, l)| *l)
                    .unwrap_or(1);
                (*doc, *tf, len)
            })
            .collect();
        Self::from_owned(owned)
    }

    /// A stream over an owned list with token offsets (phrase tests).
    #[cfg(test)]
    pub(crate) fn from_postings(list: Vec<(u64, u32, Vec<u32>)>, lens: &'a [(u64, u32)]) -> Self {
        let mut pos = PosArena::default();
        let owned: Vec<(u64, u32, u32)> = list
            .iter()
            .map(|(doc, tf, positions)| {
                pos.push(positions);
                let len = lens
                    .iter()
                    .find(|(d, _)| d == doc)
                    .map(|(_, l)| *l)
                    .unwrap_or(1);
                (*doc, *tf, len)
            })
            .collect();
        Self::with_positions(
            MergeCursor::new(
                vec![Source::Owned {
                    list: owned,
                    pos,
                    at: 0,
                }],
                1,
                None,
            ),
            true,
        )
    }

    /// Documents containing the term (the reference's doc_freq).
    pub(crate) fn df(&self) -> usize {
        self.merge.df()
    }

    /// Loads the next block: the postings up to the **source's** block end,
    /// recording the block's bound as it goes.
    ///
    /// The block is the reference's `MAX_DOC_PER_RECORD` run of the posting
    /// list, not a window of 128 postings starting wherever the cursor landed.
    /// The source knows where its block ends (a sealed chunk's decoded
    /// mini-block, the skip list item's last doc id), so the cursor stops there
    /// and the bound it hands out is exactly the writer's - a seek inside a
    /// block therefore keeps the same bound, as in the reference.
    #[inline(always)]
    pub(crate) fn load(&mut self) -> bool {
        if self.at < self.docs.len() {
            return true;
        }
        self.load_slow()
    }

    fn load_slow(&mut self) -> bool {
        // A direct block leaves the segment cursor on the block it served -
        // that is where `positions()` reads from, and nothing else moves it
        // while the block is walked. Leaving the block means consuming what is
        // left of it, otherwise the next `block_stats` would answer for the
        // same block again and the rows would come back a second time. The
        // seek path (`advance` past the block) has already cleared the flag.
        if self.pos_direct {
            self.close_direct_block();
        }
        self.docs.clear();
        self.tfs.clear();
        self.lens.clear();
        self.pos.clear();
        self.at = 0;
        self.stats_ready = false;
        self.lazy_source = None;
        self.pos_direct = false;
        // The stored bound of the block the sources are on; `None` degrades to
        // one 128-posting window and a bound computed from the postings.
        self.stored = self.merge.block_stats();
        let until = self.stored.map(|s| s.0).unwrap_or(u64::MAX);
        if self.capture {
            // A phrase child verifies only the documents where its terms align,
            // yet the eager path paid one offset rebuild per posting of the
            // block - 128 of them to keep a handful. When the block comes from
            // one sealed segment's decoded mini-block, that cursor stays on it
            // and answers `positions()` for exactly the documents a
            // verification asks about; the rest are skipped by counting their
            // term frequency (`TermDocCursor::positions`).
            let mut loaded = false;
            if let Some(src) = self.direct_positions_source() {
                if self.merge.concat && self.merge.cached.is_none() {
                    self.merge.cached = self.merge.pull_concat();
                }
                loaded = self.try_load_direct(src, until);
            }
            if !loaded {
                // A memory tail, a spilled run, or a block the source does not
                // cover alone: the per-posting path is the only one that can
                // hand back offsets for every shape.
                self.capture_eager(until);
            }
        } else if self.merge.single {
            if let Source::Segment(cur) = &mut self.merge.sources[0] {
                if cur.doc().is_some() {
                    let base = cur.pos();
                    if let Some(rows) = cur.block_rows() {
                        let n = rows
                            .iter()
                            .position(|row| *row > until)
                            .unwrap_or(rows.len())
                            .min(WAND_BLOCK);
                        if n > 0 {
                            self.docs.extend_from_slice(&rows[..n]);
                            cur.skip(n);
                            self.lazy_source = Some(0);
                            self.seg_base = base;
                        }
                    }
                }
            } else {
                let mut left = WAND_BLOCK - self.docs.len();
                while left > 0
                    && self.merge.extend_block(
                        &mut self.docs,
                        &mut self.tfs,
                        &mut self.lens,
                        left,
                        until,
                    )
                {
                    left = WAND_BLOCK.saturating_sub(self.docs.len());
                }
            }
        } else if self.merge.concat {
            let mut handled = false;
            if self.merge.cached.is_none() {
                self.merge.cached = self.merge.pull_concat();
            }
            if let Some(doc) = self.merge.cached {
                if doc <= until {
                    let src_idx = self.merge.next;
                    if let Source::Segment(cur) = &mut self.merge.sources[src_idx] {
                        if cur.doc().is_some() {
                            let base = cur.pos();
                            if let Some(rows) = cur.block_rows() {
                                let n = rows
                                    .iter()
                                    .position(|row| *row > until)
                                    .unwrap_or(rows.len())
                                    .min(WAND_BLOCK);
                                // Only take the lazy zero-copy path when this single
                                // segment block satisfies the entire TermStream block
                                // (i.e. `rows` runs up to `until` or `WAND_BLOCK`),
                                // otherwise fall back to `extend_block` which can
                                // pull from subsequent concatenated sources.
                                if n > 0
                                    && (n == WAND_BLOCK || rows.len() > n || cur.is_exhausted())
                                {
                                    self.docs.extend_from_slice(&rows[..n]);
                                    cur.skip(n);
                                    self.merge.cached = None;
                                    self.lazy_source = Some(src_idx);
                                    self.seg_base = base;
                                    handled = true;
                                }
                            }
                        }
                    }
                } else {
                    handled = true;
                }
            } else {
                handled = true;
            }
            if !handled {
                let mut left = WAND_BLOCK - self.docs.len();
                while left > 0
                    && self.merge.extend_block(
                        &mut self.docs,
                        &mut self.tfs,
                        &mut self.lens,
                        left,
                        until,
                    )
                {
                    left = WAND_BLOCK.saturating_sub(self.docs.len());
                }
            }
        } else {
            // Nothing is copied per posting here: a sealed chunk hands back its
            // decoded mini-block in one call, and the merge copies the columns.
            let mut left = WAND_BLOCK - self.docs.len();
            while left > 0
                && self.merge.extend_block(
                    &mut self.docs,
                    &mut self.tfs,
                    &mut self.lens,
                    left,
                    until,
                )
            {
                left = WAND_BLOCK.saturating_sub(self.docs.len());
            }
        }
        if self.docs.is_empty() {
            return false;
        }
        DECODE_STATS.with(|c| {
            let (blocks, postings) = c.get();
            c.set((blocks + 1, postings + self.docs.len() as u64));
        });
        self.last = *self.docs.last().expect("block is not empty");
        if self.loaded {
            self.block_id += 1;
        } else {
            self.loaded = true;
        }
        true
    }

    /// The current document (None once exhausted).
    #[inline(always)]
    pub(crate) fn doc(&mut self) -> Option<u64> {
        if !self.load() {
            return None;
        }
        self.docs.get(self.at).copied()
    }

    /// The current document's term frequency.
    pub(crate) fn tf(&mut self) -> u32 {
        if !self.load() {
            return 0;
        }
        if let Some(src_idx) = self.lazy_source {
            if let Source::Segment(cur) = &mut self.merge.sources[src_idx] {
                return cur.tf_at(self.seg_base + self.at);
            }
        }
        self.tfs.get(self.at).copied().unwrap_or(0)
    }

    /// The current document's length (BM25 dl), from the segment ordinal the
    /// cursor decoded - no search from the row id.
    pub(crate) fn len(&mut self) -> u32 {
        if !self.load() {
            return 1;
        }
        if let Some(src_idx) = self.lazy_source {
            if let Source::Segment(cur) = &mut self.merge.sources[src_idx] {
                return cur.doc_len_at_abs(self.seg_base + self.at);
            }
        }
        self.lens.get(self.at).copied().unwrap_or(1)
    }

    /// Leaves the block a direct load is serving: consumes the rest of the
    /// segment's decoded mini-block, so the merged cursor is positioned at the
    /// block's end (the reference's `MoveToCurrentDoc`-style accounting, done
    /// once per block instead of once per posting).
    fn close_direct_block(&mut self) {
        if !self.pos_direct {
            return;
        }
        self.pos_direct = false;
        let Some(idx) = self.lazy_source else { return };
        if let Source::Segment(cur) = &mut self.merge.sources[idx] {
            let rest = cur.block_rows().map_or(0, <[u64]>::len);
            cur.skip(rest);
        }
        if self.merge.concat {
            // The concat cache names the block's first row; the source has
            // moved past it, so the next `pull_concat` has to look again.
            self.merge.cached = None;
        }
    }

    /// The source whose decoded mini-block can answer `positions()` on demand,
    /// or `None` when the block cannot come from one (a memory tail, a spilled
    /// run, or a merge of overlapping sources).
    ///
    /// Needs a stored block bound that names the block's end: that is what
    /// tells `try_load_direct` how much of the mini-block belongs to this
    /// TermStream block.
    fn direct_positions_source(&self) -> Option<usize> {
        self.stored?;
        let idx = if self.merge.single {
            0
        } else if self.merge.concat {
            self.merge.next
        } else {
            return None;
        };
        matches!(self.merge.sources.get(idx), Some(Source::Segment(_))).then_some(idx)
    }

    /// Loads the block from one sealed segment's decoded mini-block without
    /// touching the position stream. `false` when that block cannot supply the
    /// whole TermStream block (it straddles sources, or the cursor has nothing
    /// decoded), in which case the caller runs the eager loop.
    fn try_load_direct(&mut self, idx: usize, until: u64) -> bool {
        let Some(Source::Segment(cur)) = self.merge.sources.get_mut(idx) else {
            return false;
        };
        if cur.doc().is_none() {
            return false;
        }
        let base = cur.pos();
        let Some(rows) = cur.block_rows() else {
            return false;
        };
        let n = rows
            .iter()
            .position(|row| *row > until)
            .unwrap_or(rows.len())
            .min(WAND_BLOCK);
        if n == 0 {
            return false;
        }
        if self.merge.concat && !(n == WAND_BLOCK || rows.len() > n || cur.is_exhausted()) {
            // The block continues into the next concatenated source; only
            // `extend_block` can pull those postings.
            return false;
        }
        self.docs.extend_from_slice(&rows[..n]);
        // `tf()`/`len()` read the decoded block lazily; the cursor is left on
        // the block's first document so `positions()` can walk it forward.
        self.lazy_source = Some(idx);
        self.seg_base = base;
        self.pos_direct = true;
        #[cfg(test)]
        {
            self.direct_blocks += 1;
        }
        true
    }

    /// The eager form of a capture block load: one offset rebuild per posting,
    /// kept for the shapes [`Self::direct_positions_available`] rules out.
    fn capture_eager(&mut self, until: u64) {
        while self.docs.len() < WAND_BLOCK {
            let Some((doc, tf, len)) = self.merge.posting() else {
                break;
            };
            if doc > until {
                break;
            }
            if materialization::reserve_elements::<u32>((tf as usize).saturating_mul(2)).is_err() {
                // The caller checks the request budget before accepting a hit.
                break;
            }
            let positions = self.merge.positions();
            self.pos.push(positions);
            self.docs.push(doc);
            self.tfs.push(tf);
            self.lens.push(len);
            self.merge.advance(doc + 1);
        }
    }

    /// The current document's token offsets.
    pub(crate) fn positions(&mut self) -> &[u32] {
        if !self.load() {
            return &[];
        }
        if self.pos_direct {
            if materialization::active()
                && materialization::reserve_elements::<u32>(self.tf() as usize).is_err()
            {
                return &[];
            }
            let want = self.seg_base + self.at;
            let Some(idx) = self.lazy_source else {
                return &[];
            };
            let Source::Segment(cur) = &mut self.merge.sources[idx] else {
                return &[];
            };
            // The cursor was left on the block's first document; walk it to the
            // one being verified. `positions()` then skips the documents in
            // between by counting their term frequency, so an unread posting
            // costs nothing. Nothing else moves the cursor while `pos_direct`
            // holds - a seek closes the direct block first - so this is always
            // a forward step.
            let have = cur.pos();
            debug_assert!(
                want >= have,
                "direct offsets would have to rewind: want {want}, cursor at {have}"
            );
            if want > have {
                cur.skip(want - have);
            }
            let offsets = cur.positions();
            #[cfg(test)]
            {
                self.offsets_built += offsets.len();
            }
            return offsets;
        }
        self.pos.get(self.at)
    }

    /// SeekDoc: position on the first document >= target.
    ///
    /// Inside the block this is a linear step. When the target lies past the
    /// block, the **merged cursor** is seeked to it first (`MergeCursor::advance`
    /// → the sealed segment's `TermDocCursor::advance`, which hops blocks
    /// through the doc skip list) and the next block is decoded from where it
    /// landed - the reference's `TermDocIterator::NextShallow` →
    /// `PostingIterator::SkipTo` path. Without it the block-max WAND would decode
    /// every block between the two positions one at a time.
    pub(crate) fn advance(&mut self, target: u64) {
        loop {
            if !self.load() {
                return;
            }
            if target <= self.last {
                let rest = &self.docs[self.at..];
                if rest[0] >= target {
                    return;
                }
                let linear_end = rest.len().min(8);
                for (offset, &d) in rest[1..linear_end].iter().enumerate() {
                    if d >= target {
                        self.at += 1 + offset;
                        return;
                    }
                }
                if linear_end == rest.len() {
                    self.at = self.docs.len();
                    return;
                }
                self.at += linear_end + rest[linear_end..].partition_point(|&d| d < target);
                return;
            }
            // The target is past this block: leave `at` at the end so `load`
            // refills, and let the cursor seek - it is the layer that owns the
            // skip list. Walking the block first would pay a step per posting
            // for a jump the skip list covers in one decode.
            self.at = self.docs.len();
            // The block this cursor was scored against is no longer the
            // block it sits in: `load` has not run yet, so `stored` still
            // holds the *old* block's (last, max_tf, pct) and `block_last()`
            // would keep claiming the cursor covers rows it has already
            // passed. The WAND reads exactly that pair to decide a cursor
            // "still covers the candidate" and adds its block bound without
            // seeking - a stale bound made it skip a term whose posting was
            // on the pivot document, so the document scored from only the
            // other term (a real answer change on enwiki: 15.15 vs 10.92).
            self.stored = None;
            self.stats_ready = false;
            // The seek takes the cursor out of this block itself; consuming the
            // rest first keeps the merged cursor consistent with the columns
            // (and lets it hop instead of stepping to the block's end).
            self.close_direct_block();
            self.lazy_source = None;
            self.merge.advance(target);
        }
    }

    /// `NextShallow` at the skip-list level: move to the block holding `target`
    /// and leave it undecoded.
    ///
    /// [`Self::advance`] decodes the block it lands in, so a cursor moved
    /// hop-by-hop pays one decode per hop even when the WAND is about to cross
    /// that block again. `TermDocIterator::NextShallow` moves the block cursor
    /// through `SkipListReader::SkipTo` and reads `BlockLastDocID()` /
    /// `BlockMaxBM25Score()` off the landed item, so a loop over an
    /// uncompetitive range decodes nothing until it stops - on a 131-term enwiki
    /// query this port decoded 15,561 blocks where the reference decodes 8,633.
    ///
    /// `Some(true)` moved, `Some(false)` cannot hop (a memory run, or a target
    /// inside the current block - the caller then runs [`Self::advance`]),
    /// `None` exhausted.
    pub(crate) fn skip_block_shallow(&mut self, target: u64) -> Option<bool> {
        let r = self.merge.skip_block_shallow(target)?;
        match r {
            true => {
                // The hop left the decoded columns for a block nobody loaded.
                // `last` is the landed block's end, so a later `advance` decides
                // correctly between an in-block step and another hop.
                self.docs.clear();
                self.tfs.clear();
                self.lens.clear();
                self.pos.clear();
                self.at = 0;
                self.stored = None;
                self.stats_ready = false;
                self.lazy_source = None;
                self.pos_direct = false;
                match self.merge.block_last_shallow() {
                    Some(last) => self.last = last,
                    None => {
                        // A hop that cannot name its block end would leave
                        // `last` claiming the whole list (every later `advance`
                        // would then step inside an empty `docs`). Fall back to
                        // decoding here so the state is honest.
                        self.load();
                        self.last = self.docs.last().copied().unwrap_or(u64::MAX);
                    }
                }
                Some(true)
            }
            false => Some(false),
        }
    }

    /// `BlockLastDocID()` of the positioned block from the skip list, without
    /// decoding.
    pub(crate) fn block_last_shallow(&mut self) -> Option<u64> {
        self.merge.block_last_shallow()
    }

    /// `GetBlockMaxInfo()` of the positioned block from the skip list.
    pub(crate) fn block_max_shallow(&mut self) -> Option<(u32, u16)> {
        self.merge.block_max_shallow()
    }

    /// Identity of the loaded block: the cache key of BlockMaxBM25Score().
    #[inline(always)]
    pub(crate) fn block_id(&mut self) -> u64 {
        self.load();
        self.block_id
    }

    /// The block's (last doc, largest tf, tf/doc-length ratio * `u16::MAX`).
    ///
    /// The first two components are the ones the writer stored for this block:
    /// a sealed chunk's doc skip list item, or the memory tail's per-128-run
    /// maximum - the same source `TermDocIterator::BlockMaxBM25Score` reads
    /// through `GetBlockMaxInfo`. Only a list without a skip item falls back to
    /// computing the bound from the decoded postings.
    #[inline(always)]
    pub(crate) fn block_stats(&mut self) -> (u64, f64, u16) {
        if !self.load() {
            return (u64::MAX, 0.0, 0);
        }
        if let Some((last, max_tf, pct)) = self.stored {
            return (last, f64::from(max_tf), pct);
        }
        if !self.stats_ready {
            // The largest tf and the largest tf/doc-length ratio of the block.
            // The ratio's winner is picked by cross-multiplication so the scan
            // pays one floating division per block instead of one per posting.
            let mut max_tf = 0u32;
            let mut best_tf = 0u64;
            let mut best_len = 1u64;
            if let Some(src_idx) = self.lazy_source {
                if let Source::Segment(cur) = &mut self.merge.sources[src_idx] {
                    for i in 0..self.docs.len() {
                        let abs_i = self.seg_base + i;
                        let tf = cur.tf_at(abs_i);
                        let len = u64::from(cur.doc_len_at_abs(abs_i).max(1));
                        max_tf = max_tf.max(tf);
                        if u64::from(tf) * best_len > best_tf * len {
                            best_tf = u64::from(tf);
                            best_len = len;
                        }
                    }
                }
            } else {
                for (tf, len) in self.tfs.iter().zip(&self.lens) {
                    let len = u64::from((*len).max(1));
                    max_tf = max_tf.max(*tf);
                    if u64::from(*tf) * best_len > best_tf * len {
                        best_tf = u64::from(*tf);
                        best_len = len;
                    }
                }
            }
            self.max_tf = f64::from(max_tf);
            self.max_pct = best_tf as f64 / best_len as f64;
            self.stats_ready = true;
        }
        let pct = (self.max_pct * f64::from(u16::MAX))
            .ceil()
            .clamp(1.0, f64::from(u16::MAX)) as u16;
        (self.last, self.max_tf, pct)
    }
}

/// A phrase unit as one WAND cursor: it lands only on documents where the
/// terms sit at consecutive offsets, and its block bound is the **minimum** of
/// the terms' block bounds - a phrase can occur no more often than its rarest
/// term (BlockMaxPhraseScore, term_doc_iterator_impl.cpp). That is what lets
/// the iterator skip a whole block without verifying each document.
pub(crate) struct PhraseCursor<'a> {
    pub(crate) children: Vec<TermStream<'a>>,
    pub(crate) unit_len: usize,
    /// `"a b"~2`'s slop (`PhraseQueryNode::GetSlop`): 0 requires the terms to be
    /// strictly adjacent, otherwise Lucene's sloppy-phrase rule applies
    /// (`phrase_doc_iterator_impl.cpp:238-368`).
    pub(crate) slop: u32,
    pub(crate) cur: Option<u64>,
    /// The phrase frequency (`tf`). Fractional for a sloppy phrase, whose
    /// frequency is the sum of `1/(1+matchLength)` over the acceptable
    /// solutions (`phrase_doc_iterator_impl.cpp:337-340`).
    pub(crate) cur_tf: f32,
    pub(crate) cur_len: u32,
    pub(crate) scratch: Vec<Vec<u32>>,
    /// cur is stale: seek_block repositioned the children without verifying any
    /// phrase occurrence.
    pub(crate) pending: bool,
    /// Documents whose offsets were decoded to answer a query (test only).
    #[cfg(test)]
    pub(crate) verified: usize,
}

impl<'a> PhraseCursor<'a> {
    pub(crate) fn new(children: Vec<TermStream<'a>>, slop: u32) -> Self {
        let unit_len = children.len();
        let mut cursor = Self {
            children,
            unit_len,
            slop,
            cur: None,
            cur_tf: 0.0,
            cur_len: 1,
            scratch: Vec::new(),
            pending: true,
            #[cfg(test)]
            verified: 0,
        };
        cursor.resolve();
        cursor
    }

    /// NextShallow (phrase_doc_iterator_impl.cpp:139): reposition the children
    /// on target at document level **without** verifying a phrase occurrence.
    /// The next resolve() pays for the verification, so a block the WAND skips
    /// never has its offsets decoded.
    pub(crate) fn seek_block(&mut self, target: u64) {
        for child in self.children.iter_mut() {
            if child.doc().is_some_and(|doc| doc < target) {
                child.advance(target);
            }
        }
        self.pending = true;
        self.cur = None;
    }

    /// The reference's Next(): verify offsets from the current position on and
    /// stop at the next document where the phrase occurs. A no-op when the
    /// cursor is already resolved.
    pub(crate) fn resolve(&mut self) {
        if !self.pending && self.cur.is_some() {
            return;
        }
        self.settle();
        self.pending = false;
    }

    /// Test-only: how many documents had their offsets decoded.
    #[cfg(test)]
    pub(crate) fn verified(&self) -> usize {
        self.verified
    }

    pub(crate) fn settle(&mut self) {
        loop {
            let mut top: Option<u64> = None;
            for child in self.children.iter_mut() {
                let Some(doc) = child.doc() else {
                    self.cur = None;
                    return;
                };
                top = Some(top.map_or(doc, |t: u64| t.max(doc)));
            }
            let Some(top) = top else {
                self.cur = None;
                return;
            };
            let mut aligned = true;
            for child in self.children.iter_mut() {
                if child.doc() != Some(top) {
                    child.advance(top);
                    if child.doc() != Some(top) {
                        aligned = false;
                    }
                }
            }
            if !aligned {
                continue;
            }
            // Phrase frequency at top, from the terms' offsets.
            #[cfg(test)]
            {
                self.verified += 1;
            }
            self.scratch.resize(self.unit_len, Vec::new());
            let (children, scratch) = (&mut self.children, &mut self.scratch);
            for (i, child) in children.iter_mut().enumerate() {
                scratch[i].clear();
                scratch[i].extend_from_slice(child.positions());
            }
            // `slop == 0` keeps the exact-adjacency path (integer frequency);
            // a sloppy phrase sums `1/(1+matchLength)` over its solutions.
            let freq: f32 = if self.slop == 0 {
                phrase_freq_lists(scratch, self.unit_len) as f32
            } else {
                phrase_freq_lists_sloppy(scratch, self.unit_len, self.slop)
            };
            if freq > 0.0 {
                self.cur = Some(top);
                self.cur_tf = freq;
                // Any child on the aligned document has the document's length.
                self.cur_len = self.children.first_mut().map(|c| c.len()).unwrap_or(1);
                return;
            }
            for child in self.children.iter_mut() {
                child.advance(top + 1);
            }
        }
    }

    pub(crate) fn doc(&mut self) -> Option<u64> {
        self.resolve();
        self.cur
    }

    /// `PhraseDocIterator::tf_` is a `float` (`phrase_doc_iterator.cppm:109`).
    pub(crate) fn tf(&mut self) -> f32 {
        self.resolve();
        self.cur_tf
    }

    /// The matched document's length (BM25 dl).
    pub(crate) fn len(&mut self) -> u32 {
        self.resolve();
        self.cur_len
    }

    pub(crate) fn block_id(&mut self) -> u64 {
        let mut id = 0u64;
        for child in self.children.iter_mut() {
            id = id.wrapping_mul(31).wrapping_add(child.block_id());
        }
        id
    }

    /// The bound covers [cur, min over the terms' block ends].
    #[inline(always)]
    pub(crate) fn block_stats(&mut self) -> (u64, f64, u16) {
        let mut last = u64::MAX;
        let mut max_tf = f64::INFINITY;
        let mut max_pct = u16::MAX;
        for child in self.children.iter_mut() {
            let (l, t, p) = child.block_stats();
            last = last.min(l);
            max_tf = max_tf.min(t);
            // A zero percentage means "no stored bound", i.e. unbounded: it may
            // not lower the phrase's bound.
            if p > 0 {
                max_pct = max_pct.min(p);
            }
        }
        if !max_tf.is_finite() || last == u64::MAX {
            return (u64::MAX, 0.0, 0);
        }
        (last, max_tf, max_pct)
    }
}

/// One searched field's clause units plus the corpus statistics BM25 needs.
pub(crate) struct WandField<'a> {
    pub n_docs: usize,
    pub total_len: u64,
    pub units: Vec<WandUnit<'a>>,
}

/// One clause unit of one field: a term or a phrase, with the idf and the
/// delta its score uses (delta_term for a term, delta_phrase for a phrase).
pub(crate) struct WandUnit<'a> {
    pub stream: WandStream<'a>,
    pub weight: f32,
    pub idf: f32,
    /// None uses the iterator's delta (its delta_term); a phrase passes its own
    /// delta_phrase.
    pub delta: Option<f32>,
}

/// Cap for one in-memory inverted index. The heavy import tests build several
/// indexes over 250k wide rows; without a cap the postings alone reached ~20 GB.
pub(crate) const TEXT_INDEX_BUDGET_BYTES: usize = 512 * 1024 * 1024;

/// The in-memory budget of one column's inverted index, overridable for tests.
///
/// Past this budget the resident tail is spilled to a sorted run (the
/// reference's `CommitOffline`) and indexing continues, so a chunk can be built
/// from several runs - the **offline** dump (`OfflineDump`, multi-source merge)
/// instead of the realtime one. 512 MiB is unreachable from a test, and the
/// cross-engine gate has to drive that path on a few tens of thousands of rows,
/// so it lowers the budget through the environment.
pub(crate) fn text_index_budget_bytes() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("INFINITY_TEXT_INDEX_BUDGET_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(TEXT_INDEX_BUDGET_BYTES)
    })
}

/// The postings in the sealed segments and unsealed tail, with stale
/// re-indexed rows removed.
pub(crate) struct MergedIndex {
    pub(crate) postings: HashMap<String, Vec<(u64, u32)>>,
}

/// A full-text index shared between the writers and every reader.
///
/// `tokio::sync::RwLock`, not `std::sync::RwLock`: a seal, a spill and an
/// insert all await while the column's index is in scope, and a `std::sync`
/// guard is not `Send` - holding one across an await made the whole statement
/// future non-`Send` and a query could not run on a runtime worker.
pub(crate) type SharedTextIndex = Arc<tokio::sync::RwLock<TextIndex>>;

/// The in-memory form of a vector index: the rows written since the last dump.
/// The reference keeps one `HnswIndexInMem` per segment; a query searches this
/// segment and merges it with the sealed (on-disk) ones.
/// One multi-vector index: the chunks it published (row ids, plus the EMVB
/// prefilter for an uncoded column) and the memory tail holding rows inserted
/// since the last dump.
///
/// It keeps **no vectors of its own**. The column's blocks hold them, and a
/// search reads a row's tokens straight out of `col_{id}_out`
/// (`BlockCursor::tensor_scores`). `seal` used to write them to a
/// `seg_*.mvec` file and map it straight back - a second copy of a column the
/// block files already store, which this index no longer produces.
///
/// A **PLAID** column follows `PlaidIndexInMem`: its chunk is the index
/// (`chunk_*.idx`, mapped), and the tail is the buffer the index has not taken
/// yet - `build_plaid` encodes it and releases it, exactly as
/// `buffered_embeddings_` is released after `BuildIndex`.
/// One dumped PLAID chunk: the index `PlaidIndexInMem::Dump` wrote, mapped, plus
/// the row id of each document it holds.
///
/// The reference keeps the ids inside the chunk (`row_ids_`, written by
/// `SaveToPtr`). This port's chunk file carries no such array - `row_cnt_` in the
/// catalog is only a count - so the ids live beside the mapping. They are a
/// slice of the document sequence, not `base_row_id + i`: the dump offset counts
/// **documents**, so a NULL tensor row would make the arithmetic name the wrong
/// row.
pub(crate) struct PlaidChunk {
    /// Row id of each document id.
    pub(crate) row_ids: Vec<u64>,
    pub(crate) index: Arc<index::plaid::PlaidIndex>,
}

/// One sealed chunk: the row ids it covers, and - when the column carries no
/// more specific index - the in-memory EMVB prefilter that ranks its
/// candidates.
pub(crate) type SealedChunk = (Arc<Vec<u64>>, Option<Arc<storage::emvb_segment::EmvbData>>);

/// Scores a batch of row ids out of the tensor column, returning `(row id,
/// exact score)` for every row it could read.
pub(crate) type ExactScorer<'a> = &'a mut dyn FnMut(&[u64]) -> Result<Vec<(u64, f32)>>;

pub(crate) struct MultiVectorIndex {
    pub(crate) dims: usize,
    pub(crate) dir: PathBuf,
    /// `ROW_ID -> token rows` for documents not yet dumped.
    pub(crate) tail: std::collections::BTreeMap<u64, Vec<Vec<f32>>>,
    /// One published chunk: the rows it covers, and - when the column carries
    /// no more specific index - the in-memory EMVB prefilter that ranks its
    /// candidates.
    ///
    /// It holds **no vectors**. `seal` used to write them to a `seg_*.mvec`
    /// file and map it straight back, which was a second copy of a column the
    /// block files already store; the rows are scored out of the column now
    /// (`BlockCursor::tensor_scores`).
    pub(crate) sealed: Vec<SealedChunk>,
    /// Bytes held by `tail`, for the unified memindex budget.
    pub(crate) tail_bytes: usize,
    /// Bumped on every tail mutation; the in-memory EMVB index is rebuilt when
    /// it lags (the reference's `EMVBIndexInMem`).
    pub(crate) tail_generation: u64,
    pub(crate) tail_emvb: std::sync::Mutex<Option<MvTailEmvb>>,
    /// PLAID options when the column carries a `USING PLAID` index.
    pub(crate) plaid_config: Option<PlaidConfig>,
    /// The reference's `PlaidIndexInMem` after `BuildIndex`: the documents
    /// written since the last dump, in the order they arrived.
    ///
    /// There is **one** of these, and a dump releases it
    /// (`own_memory_ = false`, `buffered_embeddings_.clear()`,
    /// `current_begin_row_id_ += row_count_`); it is never folded into a chunk
    /// that is already on disk. Folding is `OptimizePlaidIndex`'s job.
    pub(crate) plaid: Option<index::plaid::PlaidIndex>,
    /// Row id of each document in `plaid`.
    pub(crate) plaid_seqs: Vec<u64>,
    /// The chunks earlier dumps wrote, in `base_row_id` order.
    ///
    /// A search probes **each of them** and merges the top-k, which is what
    /// `PhysicalMatchTensorScan` does - one `SearchWithBitmask` per
    /// `chunk_index_meta`, one `AddResult` per hit. They are not merged into one
    /// index on load: that decoded every chunk and rebuilt the IVF on the read
    /// path, for a merge the optimize pass may never need.
    pub(crate) plaid_chunks: Vec<PlaidChunk>,
    /// The inverse of `plaid_seqs`: which document a row id is.
    ///
    /// The filter mask (`CalculateFilterBitmask`) needs it per query. Building
    /// the mask used to be a pass over every mirrored document with a hash
    /// probe for the tombstone set and another for the statement's predicate -
    /// tens of milliseconds on a large mirror, for a query whose search itself
    /// is a few. With the inverse, the mask costs `|dead| + |allowed|` in the
    /// common cases and nothing at all for an unfiltered scan.
    ///
    /// It must stay the exact inverse of `plaid_seqs`; `plaid_filter_mask`
    /// checks the length before trusting it and falls back to the linear build.
    pub(crate) plaid_seq_doc: std::collections::HashMap<u64, u32>,
    /// Rows this index has seen (parsed or not). `doc_count` only counts parsed
    /// documents, so a column holding a NULL/empty tensor could never look
    /// complete against the table's live rows and every search rebuilt the whole
    /// index.
    pub(crate) scanned_rows: usize,
    /// Set when a mutation dropped `plaid` (a rewritten row, or an incremental
    /// add that could not be covered), so the next search rebuilds it instead of
    /// serving from sealed brute force forever.
    pub(crate) plaid_dropped: bool,
    /// Set when `PlaidIndex::new` rejected the column's configuration, which a
    /// retry would reject the same way. It is **not** set when the buffer is
    /// over [`plaid_memory_budget`]: that bounds how much one build takes, and
    /// the rows it leaves behind wait for the next dump
    /// (`plaid_memory_room`). Refusing the column outright left it on the exact
    /// scan for the life of the process.
    ///
    /// Not persisted: the index is rebuilt from the rows on open.
    pub(crate) plaid_unavailable: bool,
    /// SMVE options when the column carries a `USING SMVE` index.
    pub(crate) smve_config: Option<SmveConfig>,
    /// The index's `pq_subspace_num` / `pq_subspace_bits`, which decide how the
    /// residual PQ splits the embedding.
    pub(crate) emvb_config: Option<EmvbConfig>,
    /// The reference's `SMVEIndexInMem` (a BMP over SMVE sparse codes).
    pub(crate) smve: Option<index::smve::SmveIndex>,
    /// Row id of each SMVE document id.
    pub(crate) smve_seqs: Vec<u64>,
}

/// `IndexOptions`' PLAID search knobs, overridable per query
/// (`SEARCH MATCH TENSOR (…, 'plaid_n_ivf_probe=32')`). The defaults are the
/// reference's (`default_values.cppm:154-157`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlaidSearchOptions {
    pub(crate) n_ivf_probe: usize,
    pub(crate) centroid_score_threshold: f32,
    pub(crate) n_doc_to_score: usize,
    pub(crate) n_full_scores: usize,
    /// rust_engine extension (`plaid_gather=true`): Gather posting-list coarse scoring
    /// instead of `approximate_score`. Off by default so default SQL stays C++-identical.
    pub(crate) gather: bool,
    /// `plaid_gather_pool` (`0` = auto): Gather shortlist size passed to `ExactScorer`.
    pub(crate) gather_pool: usize,
    /// `plaid_gather_alpha` (`0` = off): relative Gather coarse-score threshold.
    pub(crate) gather_alpha: f32,
}

impl PlaidSearchOptions {
    /// `PLAID_N_DOC_TO_SCORE_FACTOR` / `PLAID_N_FULL_SCORES_FACTOR` scale with
    /// `topn`, so the defaults are derived once `topn` is known.
    ///
    /// The centroid cut keeps the reference's `-0.1`. `search_with_bitmask`
    /// falls back to the nearest centroid when that cut would empty the probe
    /// set - the value is calibrated for L2-normalized ColBERT tokens, and an
    /// un-normalized `TENSOR(FLOAT, …)` row scores far below it.
    pub(crate) fn for_topn(topn: usize) -> Self {
        Self {
            n_ivf_probe: 8,
            centroid_score_threshold: -0.1,
            n_doc_to_score: topn.max(1) * 100,
            n_full_scores: topn.max(1) * 10,
            gather: false,
            gather_pool: 0,
            gather_alpha: 0.0,
        }
    }
}

/// The PLAID knobs of one query: the defaults above, overridden by the search
/// options the statement carries (`SEARCH MATCH TENSOR (…, 'plaid_n_ivf_probe=32')`,
/// `logical_match_tensor_scan_impl.cpp:116-152`).
pub(crate) fn plaid_search_options(
    lookup: impl Fn(&str) -> Option<String>,
    topn: usize,
) -> PlaidSearchOptions {
    let topn = topn.max(1);
    let mut options = PlaidSearchOptions::for_topn(topn);
    if let Some(v) = lookup("plaid_n_ivf_probe")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
    {
        options.n_ivf_probe = v;
    }
    if let Some(v) =
        lookup("plaid_centroid_score_threshold").and_then(|v| v.trim().parse::<f32>().ok())
    {
        options.centroid_score_threshold = v;
    }
    // The reference rejects `n_doc_to_score < topn` and
    // `n_full_scores > n_doc_to_score`; a value it would reject keeps the
    // default instead of failing the query.
    if let Some(v) = lookup("plaid_n_doc_to_score")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v >= topn)
    {
        options.n_doc_to_score = v;
    }
    if let Some(v) = lookup("plaid_n_full_scores")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v >= topn && *v <= options.n_doc_to_score)
    {
        options.n_full_scores = v;
    }
    if let Some(v) = lookup("plaid_gather") {
        options.gather = matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1");
    }
    // Gather probes per query token (unlike PLAID's shared probe set), so its sweet
    // spot for n_ivf_probe is wider than PLAID's 8; keep an explicit override.
    if options.gather && lookup("plaid_n_ivf_probe").is_none() {
        options.n_ivf_probe = 32;
    }
    if let Some(v) = lookup("plaid_gather_pool")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
    {
        options.gather_pool = v;
    }
    if let Some(v) = lookup("plaid_gather_alpha")
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| *v >= 0.0)
    {
        options.gather_alpha = v;
    }
    options
}

/// `CREATE INDEX … USING PLAID WITH (nbits=…, n_centroids=…)`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlaidConfig {
    pub(crate) nbits: u32,
    pub(crate) n_centroids: u32,
    pub(crate) colbertsar: bool,
}

/// `CREATE INDEX … USING EMVB WITH (pq_subspace_num=…, pq_subspace_bits=…)`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EmvbConfig {
    pub(crate) subspace_num: usize,
    pub(crate) subspace_bits: u32,
}

/// `CREATE INDEX … USING SMVE WITH (width=…, topk=…)`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SmveConfig {
    pub(crate) width: u32,
    pub(crate) topk: u32,
}

/// The reference's `EMVBIndexInMem` over the multi-vector tail.
pub(crate) struct MvTailEmvb {
    pub(crate) generation: u64,
    pub(crate) data: storage::emvb_segment::EmvbData,
    pub(crate) seqs: Vec<u64>,
}

/// C++ `EMVBIndexInMem`: `build_index_threshold_ = 32 * (1 << bits)` with
/// `residual_pq_subspace_bits = 8`.
pub(crate) const EMVB_BUILD_THRESHOLD: usize = 32 * 256;

/// The threshold, overridable for tests that need to exercise the build.
pub(crate) fn emvb_build_threshold() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("INFINITY_EMVB_BUILD_THRESHOLD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(EMVB_BUILD_THRESHOLD)
    })
}

/// Heap a PLAID index may take before this port declines to build it.
pub(crate) fn plaid_memory_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("INFINITY_PLAID_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512 * 1024 * 1024)
    })
}

/// Heap an SMVE (projection matrix + encoded documents + BMP) may occupy.
/// Over budget the in-memory SMVE falls back to the exact scan instead of
/// growing without bound.
pub(crate) fn smve_memory_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("INFINITY_SMVE_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1_000_000_000)
    })
}

/// Effective SMVE heap cap: never more than a quarter of the cgroup memory
/// ceiling when the container declares one, in addition to the explicit cap.
pub(crate) fn effective_smve_budget() -> usize {
    let base = smve_memory_budget();
    let Some(limit) = crate::memory::cgroup_memory_limit_bytes() else {
        return base;
    };
    let cap = usize::try_from(limit / 4).unwrap_or(usize::MAX);
    base.min(cap)
}

pub(crate) fn multivector_doc_bytes(doc: &[Vec<f32>]) -> usize {
    doc.iter().map(|t| t.len() * 4 + 4).sum()
}

/// `MaxSim` over one in-memory document: sum over query rows of the best dot
/// product against a stored row (the same formula as the mmap reader).
///
/// Delegated to [`storage::simd::maxsim_f32`], which keeps this crate's
/// `#![forbid(unsafe_code)]` intact: the width-8 kernel is `std::simd`, and the
/// dot products are what a multi-vector re-rank spends its time on
/// (`nq * nd * dim` multiply-adds per candidate).
pub(crate) fn maxsim_tokens(query: &[Vec<f32>], doc: &[Vec<f32>]) -> f32 {
    storage::simd::maxsim_f32(query, doc)
}

fn rerank_tensor_hits(hits: &mut [(u64, f32)], rank: ExactScorer<'_>) -> Result<()> {
    materialization::reserve_elements::<u64>(hits.len())?;
    materialization::reserve_elements::<(u64, f32)>(hits.len())?;
    let seqs: Vec<u64> = hits.iter().map(|(seq, _)| *seq).collect();
    let scored: HashMap<u64, f32> = rank(&seqs)?.into_iter().collect();
    for (seq, score) in hits {
        if let Some(exact) = scored.get(seq) {
            *score = *exact;
        }
    }
    Ok(())
}

impl MultiVectorIndex {
    pub(crate) fn new(
        dir: PathBuf,
        dims: usize,
        plaid_config: Option<PlaidConfig>,
        smve_config: Option<SmveConfig>,
        emvb_config: Option<EmvbConfig>,
    ) -> Self {
        Self {
            dims,
            dir,
            tail: Default::default(),
            sealed: Vec::new(),
            tail_bytes: 0,
            tail_generation: 0,
            tail_emvb: std::sync::Mutex::new(None),
            plaid_config,
            plaid: None,
            plaid_seqs: Vec::new(),
            plaid_chunks: Vec::new(),
            plaid_seq_doc: std::collections::HashMap::new(),
            scanned_rows: 0,
            plaid_dropped: false,
            plaid_unavailable: false,
            smve_config,
            emvb_config,
            smve: None,
            smve_seqs: Vec::new(),
        }
    }

    pub(crate) fn doc_count(&self) -> usize {
        // Every document the index can answer for: the buffer neither index has
        // taken, the memory index, and each dumped chunk.
        self.tail.len()
            + self.sealed.iter().map(|(ids, _)| ids.len()).sum::<usize>()
            + self.plaid.as_ref().map_or(0, |p| p.doc_num() as usize)
            + self
                .plaid_chunks
                .iter()
                .map(|chunk| chunk.row_ids.len())
                .sum::<usize>()
    }

    /// The rows still in the memory tail, in row order.
    ///
    /// A caller that replaces this index with one loaded from its chunks hands
    /// these back through [`Self::insert`], which keeps them searchable and - now
    /// that `plaid` covers every document of `plaid_seqs` - appends them to the
    /// loaded PLAID index instead of dropping them.
    pub(crate) fn tail_rows(&self) -> Vec<(u64, Vec<Vec<f32>>)> {
        self.tail
            .iter()
            .map(|(seq, doc)| (*seq, doc.clone()))
            .collect()
    }

    pub(crate) fn insert(&mut self, seq: u64, doc: Vec<Vec<f32>>) {
        let replacing = self.tail.contains_key(&seq);
        // The PLAID document list is `plaid_seqs`, which a cold start restores
        // without the sealed readers, so coverage is measured against it rather
        // than against `doc_count()`.
        let covered = self
            .plaid
            .as_ref()
            .is_some_and(|p| p.doc_num() as usize == self.plaid_seqs.len());
        // The reference's `PlaidIndexInMem::Insert`: once a trained index
        // covers every document, a new row is added to it **directly**. The raw
        // tokens were only the buffer the build consumed, and
        // `BuildIndexWithGlobalCentroids` clears that buffer afterwards - so a
        // row the index holds must not be kept here as well. It used to be, and
        // every vector of a built index existed twice (once as f32 tokens, once
        // as centroid ids + residual codes).
        //
        // `add_multiple_docs_embeddings` takes the flat tokens and encodes them;
        // the buffer is a transient for that call only.
        if self.plaid.is_some() {
            let mut attempted = false;
            let mut appended = false;
            if !replacing && covered {
                attempted = true;
                let flat: Vec<f32> = doc.iter().flatten().copied().collect();
                if let Some(index) = self.plaid.as_mut() {
                    appended = index
                        .add_multiple_docs_embeddings(&flat, &[doc.len() as u32])
                        .is_ok();
                }
            }
            if appended {
                // A row that was buffered before (a re-add of a row the index
                // had not taken yet) must not stay in both places.
                if let Some(old) = self.tail.remove(&seq) {
                    self.tail_bytes = self.tail_bytes.saturating_sub(multivector_doc_bytes(&old));
                    self.tail_generation += 1;
                }
                self.plaid_seqs.push(seq);
                self.plaid_seq_doc
                    .insert(seq, (self.plaid_seqs.len() - 1) as u32);
                return;
            }
            // Only two cases need a rebuild: the encode was refused (the index
            // is in an unknown state), or this row id **already** has a
            // document in the index (`plaid_seqs` would then name two documents
            // for one row). Neither an `UPDATE` nor a `DELETE` is either of
            // them: `UPDATE` writes a new row id and tombstones the old one,
            // and the tombstone mask hides it.
            let duplicated = self.plaid_seq_doc.contains_key(&seq);
            if attempted || duplicated {
                self.plaid = None;
                self.plaid_seqs.clear();
                self.plaid_seq_doc.clear();
                self.plaid_dropped = true;
            }
        }
        // `SMVEIndexInMem::BuildFromColumn` runs per inserted block; the BMP
        // accepts one document at a time, incrementally (no per-row rebuild).
        // A row id already present in `smve_seqs` (a same-id re-add/update that
        // bypassed `tail`) would name two documents for one row; drop the
        // in-memory SMVE and let the exact scan answer rather than return a
        // duplicate row id.
        let smve_duplicate_or_out_of_order = self.smve_seqs.last().is_some_and(|last| seq <= *last);
        if let Some(index) = self.smve.as_mut() {
            let label = index.row_count() as u32;
            if replacing
                || smve_duplicate_or_out_of_order
                || index.add_document(label, &doc).is_err()
            {
                self.smve = None;
                self.smve_seqs.clear();
            } else {
                self.smve_seqs.push(seq);
                // Check the memory budget at power-of-two growth points so
                // `heap_bytes` is amortised over the writes, not paid per row.
                if index.row_count().is_power_of_two()
                    && index.heap_bytes() > effective_smve_budget()
                {
                    self.smve = None;
                    self.smve_seqs.clear();
                }
            }
        }
        if let Some(old) = self.tail.remove(&seq) {
            self.tail_bytes = self.tail_bytes.saturating_sub(multivector_doc_bytes(&old));
        }
        self.tail_bytes += multivector_doc_bytes(&doc);
        self.tail.insert(seq, doc);
        self.tail_generation += 1;
    }

    /// Records that the write hook handed this index one row.
    ///
    /// [`Self::insert`] cannot do it: a NULL (or unparseable) tensor cell adds
    /// no document, and the row would then never count towards
    /// [`Self::is_complete`] - every search would rebuild the whole index,
    /// PLAID training included. The rebuild sets the counter to the rows it
    /// scanned instead, so this is only for the per-row write path.
    pub(crate) fn note_row(&mut self) {
        self.scanned_rows += 1;
    }

    pub(crate) fn remove(&mut self, seq: u64) {
        if let Some(old) = self.tail.remove(&seq) {
            self.tail_bytes = self.tail_bytes.saturating_sub(multivector_doc_bytes(&old));
            self.tail_generation += 1;
        }
        // Nothing else. Neither index has a per-document delete - the reference
        // does not either - and the tombstone is a **bitmask**: `search` passes
        // `dead` (and the statement's `allowed` set) into
        // `plaid_filter_mask` / the SMVE `permitted` array, so a deleted row is
        // never a candidate.
        //
        // This used to drop both indexes on a delete. That alone made a `DELETE`
        // cost a full rebuild of the column, and worse, `plaid_dropped` stayed
        // set: `is_complete` is `scanned_rows >= live_rows && (!plaid_dropped ||
        // plaid_unavailable)`, so **every later query** retrained the index.
    }

    /// Whether this column's queries can reach the EMVB chunks.
    ///
    /// A PLAID or SMVE index answers a `SEARCH MATCH TENSOR` from its own
    /// structures and returns before the EMVB prefilter runs, so a segment's
    /// `.emvb` file would never be read. Anything else - a bare
    /// multi-vector column, or a column indexed with EMVB itself - does reach
    /// it, and needs the chunk.
    pub(crate) fn wants_emvb_chunk(&self) -> bool {
        self.plaid.is_none() && self.smve.is_none()
    }

    /// Builds the reference's `PlaidIndexInMem` over every buffered document.
    ///
    /// Called before the tail is sealed (the reference builds it while the
    /// embeddings are still in `buffered_embeddings_`). Below
    /// `max(256, n_centroids * 32)` embeddings the reference leaves the index
    /// unbuilt and the caller falls back to an exhaustive scan of the range.
    pub(crate) fn build_plaid(&mut self) {
        if std::env::var_os("INFINITY_DEBUG_PLAN").is_some() {
            eprintln!(
                "DEBUG build_plaid cfg={:?} tail={}",
                self.plaid_config,
                self.tail.len()
            );
        }
        let Some(cfg) = self.plaid_config else {
            return;
        };
        // `IsIncrementalMode`: a trained index takes the buffered rows directly
        // (`BuildIndexWithGlobalCentroids`), with no retraining and no minimum
        // size - the centroids it already holds are the ones the new rows are
        // encoded against. Falling through to the training branch instead
        // retrained over the whole segment on every checkpoint.
        if self.plaid.is_some() && !self.tail.is_empty() && self.append_tail_to_plaid() {
            return;
        }
        let total_all: usize = self.tail.values().map(Vec::len).sum();
        let avg_tokens = (total_all / self.tail.len().max(1)).max(1);
        // `PlaidIndexInMem` is capped by `mem_index_capacity`
        // (`default_values.cppm:114`) and dumps what the cap allowed; the rest of
        // the buffer waits for the next dump. The budget plays the cap's role
        // here because this port has no buffer manager behind the index - a
        // buffer past it is a reason to build **less**, not a reason to give the
        // column up to the exact scan for the life of the process.
        let cap = self
            .plaid_memory_room(avg_tokens, cfg.nbits)
            .saturating_mul(avg_tokens);
        // Do not reserve for the whole tail when the memory ceiling only lets
        // `cap` tokens in: the estimate is an average, so a long-document tail
        // could reserve gigabytes it then never fills.
        let estimated_tokens = self.tail.len().saturating_mul(avg_tokens).min(cap);
        let mut flat = Vec::with_capacity(estimated_tokens.saturating_mul(self.dims.max(1)));
        let mut lens = Vec::new();
        let mut seqs = Vec::new();
        for (seq, doc) in &self.tail {
            if flat.len() / self.dims.max(1) >= cap {
                break;
            }
            seqs.push(*seq);
            lens.push(doc.len() as u32);
            for token in doc {
                flat.extend_from_slice(token);
            }
        }
        let total = flat.len() / self.dims.max(1);
        let threshold = 256usize.max(cfg.n_centroids as usize * 32);
        if total < threshold {
            return;
        }
        let mut k = if cfg.n_centroids == 0 {
            index::plaid::PlaidIndex::compute_auto_n_centroids(total as u64)
        } else {
            cfg.n_centroids
        };
        while k > 8 && total < 32 * k as usize {
            k >>= 1;
        }
        k = k.div_ceil(8) * 8;
        if k as usize > total {
            return;
        }
        let Ok(mut index) =
            index::plaid::PlaidIndex::new(0, self.dims as u32, cfg.nbits, k, cfg.colbertsar)
        else {
            // The configuration itself is rejected: retrying would fail the same
            // way, so this one is final (unlike a budget shortfall).
            self.plaid_unavailable = true;
            return;
        };
        if index.train(k, &flat, total, 4).is_err() {
            // Not recorded as final: a failed training can be transient (heap
            // pressure), and the next build may succeed.
            return;
        }
        if index.add_multiple_docs_embeddings(&flat, &lens).is_err() {
            return;
        }
        self.plaid = Some(index);
        self.plaid_seq_doc = seqs
            .iter()
            .enumerate()
            .map(|(doc, seq)| (*seq, doc as u32))
            .collect();
        self.plaid_seqs = seqs;
        self.plaid_dropped = false;
        self.plaid_unavailable = false;
        // The documents the index took are no longer buffered - the buffer was
        // the build's input, not a second copy of the data
        // (`buffered_embeddings_.clear` in the reference). Rows the cap kept out
        // stay, and the next dump takes them.
        for seq in &self.plaid_seqs {
            self.tail.remove(seq);
        }
        self.tail_bytes = self
            .tail
            .values()
            .map(|doc| multivector_doc_bytes(doc))
            .sum();
        self.tail_generation += 1;
    }

    /// How many documents the in-process index may hold under
    /// [`plaid_memory_budget`].
    ///
    /// One document costs a packed residual and a centroid id per token. The
    /// reference bounds the same thing with `mem_index_capacity` and dumps when
    /// it is reached; here the budget does, because the index lives in the
    /// process rather than in a buffer manager.
    fn plaid_memory_room(&self, avg_tokens: usize, nbits: u32) -> usize {
        let packed_dim = (self.dims * nbits as usize).div_ceil(8);
        let per_doc = (packed_dim + 4) * avg_tokens.max(1);
        (plaid_memory_budget() / per_doc.max(1)).max(1)
    }

    /// `BuildIndexWithGlobalCentroids`: encodes the buffered documents against
    /// the centroids `plaid` already holds and appends them.
    ///
    /// The append takes what the budget allows, exactly as the build does; the
    /// rest stays buffered for the next dump. Returns `false` only when the
    /// encode itself failed - PLAID has no per-document delete, so a
    /// half-updated index is dropped and the buffer is left whole for the
    /// rebuild that `plaid_dropped` schedules.
    fn append_tail_to_plaid(&mut self) -> bool {
        let Some(cfg) = self.plaid_config else {
            return false;
        };
        let avg_tokens =
            (self.tail.values().map(Vec::len).sum::<usize>() / self.tail.len().max(1)).max(1);
        let embedded = self.plaid.as_ref().map_or(0, |p| p.doc_num() as usize);
        let room = self
            .plaid_memory_room(avg_tokens, cfg.nbits)
            .saturating_sub(embedded);
        let mut taken: Vec<u64> = Vec::new();
        let mut failed = false;
        for (seq, doc) in &self.tail {
            if taken.len() >= room {
                break;
            }
            let flat: Vec<f32> = doc.iter().flatten().copied().collect();
            let Some(index) = self.plaid.as_mut() else {
                failed = true;
                break;
            };
            if index
                .add_multiple_docs_embeddings(&flat, &[doc.len() as u32])
                .is_err()
            {
                failed = true;
                break;
            }
            taken.push(*seq);
        }
        if failed {
            self.plaid = None;
            self.plaid_seqs.clear();
            self.plaid_seq_doc.clear();
            self.plaid_dropped = true;
            return false;
        }
        for seq in &taken {
            self.plaid_seqs.push(*seq);
            self.plaid_seq_doc
                .insert(*seq, (self.plaid_seqs.len() - 1) as u32);
            if let Some(doc) = self.tail.remove(seq) {
                self.tail_bytes = self.tail_bytes.saturating_sub(multivector_doc_bytes(&doc));
            }
        }
        self.tail_generation += 1;
        true
    }

    /// Whether this index can answer every live row: it has scanned them all and
    /// no mutation has dropped the PLAID index since - unless PLAID cannot exist
    /// here at all, in which case the sealed scan is the final answer rather
    /// than a state to repair.
    pub(crate) fn is_complete(&self, live_rows: usize) -> bool {
        self.scanned_rows >= live_rows && (!self.plaid_dropped || self.plaid_unavailable)
    }

    /// C++: `SMVEIndexInMem::BuildFromColumn` over the buffered documents.
    ///
    /// Only a full build over every row is valid. Once rows have been sealed,
    /// `tail` holds just the rows written since that dump; building over it
    /// would replace the whole-column SMVE index with a partial one and drop
    /// every earlier row from the indexed answers. Append-only writes after a
    /// build already update `self.smve` in place, so an existing index is kept
    /// as is.
    pub(crate) fn build_smve(&mut self) {
        if std::env::var_os("INFINITY_DEBUG_PLAN").is_some() {
            eprintln!(
                "DEBUG build_smve cfg={:?} tail={}",
                self.smve_config,
                self.tail.len()
            );
        }
        if self.smve.is_some() || !self.sealed.is_empty() {
            return;
        }
        let Some(cfg) = self.smve_config else {
            return;
        };
        let mut docs: Vec<(u32, &[Vec<f32>])> = Vec::with_capacity(self.tail.len());
        let mut seqs = Vec::with_capacity(self.tail.len());
        for (i, (seq, doc)) in self.tail.iter().enumerate() {
            seqs.push(*seq);
            docs.push((i as u32, doc.as_slice()));
        }
        if docs.is_empty() {
            return;
        }
        // Pre-flight bound: a worst-case code has `min(width, tokens * topk)`
        // distinct terms per document, and each entry ends up in the docs
        // copy plus forward/inverted tables. Refuse before allocating when the
        // estimate already exceeds the SMVE budget instead of peaking past it
        // and dropping the result afterwards.
        let entries_bound: usize = docs
            .iter()
            .map(|(_, tokens)| {
                tokens
                    .len()
                    .saturating_mul(cfg.topk as usize)
                    .min(cfg.width as usize)
            })
            .fold(0usize, usize::saturating_add);
        let estimated = self
            .dims
            .saturating_mul(cfg.width as usize)
            .saturating_mul(4)
            .saturating_add(docs.len().saturating_mul(64))
            .saturating_add(entries_bound.saturating_mul(28));
        if estimated > effective_smve_budget() {
            return;
        }
        let mut index = index::smve::SmveIndex::new(cfg.width, cfg.topk, self.dims as u32);
        if index.build_from_column_refs(&docs).is_ok()
            && index.heap_bytes() <= effective_smve_budget()
        {
            self.smve = Some(index);
            self.smve_seqs = seqs;
        }
    }

    /// C++: `EMVBIndexInMem` over the memory tail (`build_index_threshold_`).
    ///
    /// Not called: the tail is sealed right after it is filled, and the chunk
    /// writer serializes the raw tokens itself — building the memory-side EMVB
    /// first cost 1.0-1.5 s of a 20k-row create and its result was dropped by
    /// the seal (`MultiVectorIndex::seal`). Kept as the reference's shape for
    /// when a query path reads the tail index directly.
    #[allow(dead_code)]
    pub(crate) fn build_emvb_tail(&self) {
        let tail_embeddings: usize = self.tail.values().map(Vec::len).sum();
        if tail_embeddings < emvb_build_threshold() {
            return;
        }
        let mut guard = self.tail_emvb.lock().unwrap();
        if guard
            .as_ref()
            .map(|t| t.generation != self.tail_generation)
            .unwrap_or(true)
        {
            let mut docs: Vec<(u32, &[Vec<f32>])> = Vec::with_capacity(self.tail.len());
            let mut seqs = Vec::with_capacity(self.tail.len());
            for (i, (seq, doc)) in self.tail.iter().enumerate() {
                docs.push((i as u32, doc.as_slice()));
                seqs.push(*seq);
            }
            let (subspace_num, subspace_bits) = match self.emvb_config {
                Some(cfg) => (cfg.subspace_num, cfg.subspace_bits),
                // No `USING EMVB` definition: keep the inference `build_emvb`
                // makes for a bare call.
                None => (if self.dims.is_multiple_of(8) { 8 } else { 1 }, 8),
            };
            let data = storage::emvb_segment::build_emvb_with(
                self.dims,
                0,
                &docs,
                subspace_num,
                subspace_bits,
            );
            *guard = Some(MvTailEmvb {
                generation: self.tail_generation,
                data,
                seqs,
            });
        }
    }

    /// Publishes the memory tail as one chunk per `ROW_ID` segment: the row ids
    /// it covers plus, for an uncoded column, the in-memory EMVB prefilter.
    ///
    /// The chunk used to be a `seg_*.mvec` file holding a copy of the tokens,
    /// mapped straight back. The block files already hold them, so a chunk is
    /// now the list of rows it published and the vectors are read from the
    /// column at search time (`BlockCursor::tensor_scores`).
    pub(crate) fn seal(&mut self) {
        // A PLAID column's chunk **is** the index (`write_plaid_index`); its
        // tail is `build_plaid`'s input, and the rows the cap left behind are
        // scored exactly from the column. Publishing them here would count them
        // twice: `doc_count` adds the mirror's documents and this list.
        if self.plaid_config.is_some() {
            return;
        }
        if self.tail.is_empty() {
            return;
        }
        #[allow(clippy::type_complexity)]
        let mut by_segment: std::collections::BTreeMap<u64, Vec<(u64, Vec<Vec<f32>>)>> =
            Default::default();
        for (seq, doc) in std::mem::take(&mut self.tail) {
            by_segment.entry(seq >> 32).or_default().push((seq, doc));
        }
        self.tail_bytes = 0;
        self.tail_generation += 1;
        for (segment, mut rows) in by_segment {
            rows.sort_by_key(|(seq, _)| *seq);
            let ids: Arc<Vec<u64>> = Arc::new(rows.iter().map(|(seq, _)| *seq).collect());
            // The prefilter ranks candidates; it is a PQ code per token, not a
            // copy of the vectors, so it stays in memory. A PLAID or SMVE index
            // answers from its own structures and never consults it, which is
            // why it is only built when nothing more specific will answer.
            let pq = if self.wants_emvb_chunk() {
                let emvb: Vec<(u32, &[Vec<f32>])> = rows
                    .iter()
                    .zip(ids.iter())
                    .map(|((_, doc), seq)| ((*seq & 0xffff_ffff) as u32, doc.as_slice()))
                    .collect();
                let (subspace_num, subspace_bits) = match self.emvb_config {
                    Some(cfg) => (cfg.subspace_num, cfg.subspace_bits),
                    // No `USING EMVB` definition: the inference `build_emvb`
                    // makes for a column without one.
                    None => (if self.dims.is_multiple_of(8) { 8 } else { 1 }, 8),
                };
                Some(Arc::new(storage::emvb_segment::build_emvb_with(
                    self.dims,
                    (segment & 0xffff_ffff) as u32,
                    &emvb,
                    subspace_num,
                    subspace_bits,
                )))
            } else {
                None
            };
            self.sealed.push((ids, pq));
        }
    }

    /// Top-k over sealed chunks and the memory tail, skipping tombstoned rows.
    ///
    /// `exact` scores rows out of the column for the paths that have no coded
    /// index (the published chunks, an SMVE re-rank). It takes a batch because
    /// a row is one `&[f32]` slice of a block: scoring them one at a time would
    /// re-map the same block per candidate.
    pub(crate) fn search(
        &self,
        query: &[Vec<f32>],
        k: usize,
        dead: &common::RowBitmap,
        mut exact: Option<ExactScorer<'_>>,
        plaid: &PlaidSearchOptions,
        allowed: Option<&std::collections::HashSet<u64>>,
    ) -> Result<Vec<(u64, f32)>> {
        // A built PLAID index answers the query directly: IVF probing, an
        // approximate pass over the candidates and an exact residual rerank
        // (the reference's `PlaidIndex::SearchWithBitmask`). Deleted rows are
        // excluded by the bitmask.
        // `PlaidIndex::SearchWithBitmask`, once for the memory index and once
        // per dumped chunk. `PhysicalMatchTensorScan` does the same: one
        // `SearchWithBitmask` per `chunk_index_meta`, every hit added to the
        // same top-k, and no merge of the chunks on the read path.
        if materialization::active() {
            materialization::reserve_elements::<f32>(query.iter().map(Vec::len).sum())?;
        }
        let flat: Vec<f32> = query.iter().flatten().copied().collect();
        let topn = k.max(1);
        let n_doc = plaid.n_doc_to_score.max(topn);
        let n_full = plaid.n_full_scores.clamp(topn, n_doc);
        let has_exact = exact.is_some();
        let search_plaid = |index: &index::plaid::PlaidIndex, mask: &index::plaid::Bitmask| {
            if plaid.gather {
                // Gather mode returns a coarse-ranked pool to the column's `ExactScorer`
                // (which runs below on all collected hits) instead of narrowing to `topn`
                // with PLAID's residual codes first. Without an `ExactScorer` (index-only
                // callers), fall back to PLAID's residual rerank over the Gather scores.
                let pool = if has_exact {
                    if plaid.gather_pool > 0 {
                        plaid.gather_pool.max(topn)
                    } else {
                        topn.saturating_mul(25)
                            .clamp(500, 2000)
                            .min(n_doc)
                            .max(topn)
                    }
                } else {
                    topn
                };
                let cfg = index::plaid::PlaidGatherConfig {
                    n_ivf_probe: plaid.n_ivf_probe,
                    top_n: pool,
                    alpha: plaid.gather_alpha,
                    alpha_k: topn,
                    residual_rerank: !has_exact,
                    n_full_scores: n_full,
                };
                if materialization::active() {
                    return index.search_gather_bounded(
                        &flat,
                        query.len(),
                        mask,
                        cfg,
                        materialization::reserve,
                    );
                }
                return Ok(index.search_gather(&flat, query.len(), mask, cfg));
            }
            if materialization::active() {
                index.search_with_bitmask_bounded(
                    &flat,
                    query.len(),
                    topn,
                    mask,
                    plaid.n_ivf_probe,
                    plaid.centroid_score_threshold,
                    n_doc,
                    n_full,
                    materialization::reserve,
                )
            } else {
                Ok(index.search_with_bitmask(
                    &flat,
                    query.len(),
                    topn,
                    mask,
                    plaid.n_ivf_probe,
                    plaid.centroid_score_threshold,
                    n_doc,
                    n_full,
                ))
            }
        };
        let mut hits: Vec<(u64, f32)> = Vec::new();
        let mut indexed = false;
        if let Some(index) = &self.plaid {
            if index.doc_num() as usize == self.plaid_seqs.len() {
                indexed = true;
                // `CalculateFilterBitmask` + the tombstone mask: only rows the
                // statement admits take part in the search.
                materialization::reserve_elements::<u64>((index.doc_num() as usize).div_ceil(64))?;
                let mask = self.plaid_filter_mask(index.doc_num() as usize, dead, allowed);
                let result = search_plaid(index, &mask)?;
                materialization::reserve_elements::<(u64, f32)>(result.ids.len())?;
                hits.extend(
                    result
                        .ids
                        .iter()
                        .zip(&result.scores)
                        .filter_map(|(id, score)| {
                            self.plaid_seqs.get(*id as usize).map(|seq| (*seq, *score))
                        }),
                );
            }
        }
        for chunk in &self.plaid_chunks {
            indexed = true;
            materialization::reserve_elements::<u64>(chunk.row_ids.len().div_ceil(64))?;
            let mask = plaid_mask_rows(&chunk.row_ids, dead, allowed);
            let result = search_plaid(&chunk.index, &mask)?;
            materialization::reserve_elements::<(u64, f32)>(result.ids.len())?;
            hits.extend(
                result
                    .ids
                    .iter()
                    .zip(&result.scores)
                    .filter_map(|(id, score)| {
                        chunk.row_ids.get(*id as usize).map(|seq| (*seq, *score))
                    }),
            );
        }
        if indexed {
            // The residual codes rank the shortlist; the column holds the
            // float32 tokens. `ExactScorer` re-scores the rows the probe
            // returned the way the SMVE branch does, which removes the code's
            // quantization error from the score the caller sees. It costs one
            // batch over `topn` rows (200 by default), and without it the
            // ranking carries `±0.1` per token at a coarse centroid budget:
            // an unrelated unit whose codes under-reconstruct their magnitude
            // wins the MaxSim outright.
            if let Some(rank) = exact.as_mut() {
                rerank_tensor_hits(&mut hits, *rank)?;
            }

            // A short answer is the probe's answer, not a missing table: IVF
            // visited `n_ivf_probe` centroids and `centroid_score_threshold` may
            // have dropped more, which is what the reference returns as well -
            // the caller merges the chunks and does not rescan them. Rescanning
            // here (every document, decoded and scored exactly) was the query
            // path's dominant cost and disagreed with the index: the exact rows
            // it added ranked above the approximate ones, so one query answered
            // two ways depending on what was published.
            //
            // The buffer neither index has taken is the one exception, exactly
            // the `(start_offset, row_count)` range an unbuilt
            // `PlaidIndexInMem` returns: those rows have no index entry, so they
            // are scored from their tokens.
            let admit =
                |seq: u64| !dead.contains(seq) && allowed.is_none_or(|set| set.contains(&seq));
            for (seq, doc) in &self.tail {
                if doc.is_empty() || !admit(*seq) {
                    continue;
                }
                materialization::reserve_elements::<(u64, f32)>(1)?;
                hits.push((*seq, maxsim_tokens(query, doc)));
            }
            hits.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.0.cmp(&b.0))
            });
            hits.truncate(k);
            return Ok(hits);
        }
        // `SMVEIndexInMem::Search`: BMP over the sparse codes yields candidates
        // that the reference re-ranks with exact MaxSim from the column; the
        // `exact` callback supplies that score here.
        if let Some(index) = &self.smve {
            if index.row_count() == self.smve_seqs.len() {
                let filter_active = !dead.is_empty() || allowed.is_some();
                let candidate_k = k.max(1).saturating_mul(5);
                materialization::reserve(index.search_workspace_bytes(
                    query.len(),
                    candidate_k,
                    1,
                ))?;
                let (scores, docs) = if filter_active {
                    index.search_candidates_filtered(query, candidate_k, |label| {
                        self.smve_seqs.get(label as usize).is_some_and(|seq| {
                            !dead.contains(*seq) && allowed.is_none_or(|set| set.contains(seq))
                        })
                    })
                } else {
                    index.search_candidates(query, candidate_k, None)
                };
                materialization::reserve_elements::<(u64, f32)>(docs.len())?;
                let mut hits: Vec<(u64, f32)> = docs
                    .iter()
                    .zip(&scores)
                    .filter_map(|(doc, score)| {
                        self.smve_seqs.get(*doc as usize).map(|seq| (*seq, *score))
                    })
                    .filter(|(seq, _)| !dead.contains(*seq))
                    .collect();
                // All over-fetched candidates are exact re-ranked; truncating
                // to `k` before this step made `overfetch` pure cost.
                if let Some(rank) = exact.as_mut() {
                    rerank_tensor_hits(&mut hits, *rank)?;
                }
                // Same rule as the PLAID branch: a short answer means the BMP
                // candidates did not cover the query, and the exact scans below
                // are what makes `topn` mean `topn`.
                if hits.len() >= k {
                    hits.sort_by(|a, b| {
                        b.1.partial_cmp(&a.1)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then(a.0.cmp(&b.0))
                    });
                    hits.truncate(k);
                    return Ok(hits);
                }
            }
        }
        let mut hits: Vec<(u64, f32)> = Vec::new();
        // The statement's filter, as the reference's bitmask: a document it
        // rejects is never a candidate, so the cuts below count rows the query
        // may actually return.
        let keep = |seq: u64| !dead.contains(seq) && allowed.is_none_or(|set| set.contains(&seq));
        // A published chunk holds no vectors any more: its prefilter names the
        // candidates and the column scores them, one batch for every chunk.
        let mut candidates: Vec<u64> = Vec::new();
        for (ids, pq) in &self.sealed {
            let admit = |doc: usize| ids.get(doc).copied().is_some_and(keep);
            let docs: Vec<usize> = match pq {
                // `candidate_docs_filtered`: the filter is part of the prefilter,
                // not a pass over its answer. Applied afterwards, a chunk of
                // deleted rows used up the candidate budget and the query came
                // back short of `k` while live rows were still there.
                Some(pq) if ids.len() > 256 => {
                    let want = k.saturating_mul(4).max(64).min(ids.len());
                    let view = pq.view();
                    materialization::reserve(view.search_workspace_bytes(query.len()))?;
                    materialization::reserve_elements::<usize>(want)?;
                    view.search_filtered(
                        query,
                        want,
                        index::emvb::EmvbSearchOptions::for_topk(want),
                        &admit,
                    )
                    .into_iter()
                    .map(|(doc, _)| doc as usize)
                    .collect()
                }
                _ => {
                    let mut docs = Vec::new();
                    for doc in (0..ids.len()).filter(|doc| admit(*doc)) {
                        materialization::reserve_elements::<usize>(1)?;
                        docs.push(doc);
                    }
                    docs
                }
            };
            materialization::reserve_elements::<u64>(docs.len())?;
            candidates.extend(docs.into_iter().filter_map(|doc| ids.get(doc).copied()));
        }
        if let Some(rank) = exact.as_mut() {
            materialization::reserve_elements::<(u64, f32)>(candidates.len())?;
            hits.extend(rank(&candidates)?);
        }
        // The memory segment: once the tail holds enough embeddings the
        // reference builds an in-memory `EMVBIndex` and searches it; the
        // survivors are re-scored exactly from the raw tokens.
        let tail_embeddings: usize = self.tail.values().map(Vec::len).sum();
        if tail_embeddings >= emvb_build_threshold() {
            let mut guard = self.tail_emvb.lock().unwrap();
            if guard
                .as_ref()
                .map(|t| t.generation != self.tail_generation)
                .unwrap_or(true)
            {
                if materialization::active() {
                    materialization::reserve(storage::emvb_segment::build_emvb_workspace_bytes(
                        self.dims,
                        self.tail.len(),
                        tail_embeddings,
                    ))?;
                }
                let mut docs: Vec<(u32, &[Vec<f32>])> = Vec::with_capacity(self.tail.len());
                let mut seqs = Vec::with_capacity(self.tail.len());
                for (i, (seq, doc)) in self.tail.iter().enumerate() {
                    docs.push((i as u32, doc.as_slice()));
                    seqs.push(*seq);
                }
                let data = storage::emvb_segment::build_emvb(self.dims, 0, &docs);
                *guard = Some(MvTailEmvb {
                    generation: self.tail_generation,
                    data,
                    seqs,
                });
            }
            if let Some(tail) = guard.as_ref() {
                // `keep` is the reference's bitmask, applied to the candidates:
                // asking for `k` is enough because the cut only ever counts live
                // rows (the old `k + dead.len()` over-fetch could still come
                // back short whenever the statement's own predicate - not just a
                // delete - excluded candidates).
                let admit = |doc: usize| tail.seqs.get(doc).copied().is_some_and(keep);
                let view = tail.data.view();
                materialization::reserve(view.search_workspace_bytes(query.len()))?;
                materialization::reserve_elements::<(u64, f32)>(topn.min(tail.seqs.len()))?;
                for (doc, _) in view.search_filtered(
                    query,
                    k.max(1),
                    index::emvb::EmvbSearchOptions::for_topk(k.max(1)),
                    &admit,
                ) {
                    let Some(seq) = tail.seqs.get(doc as usize) else {
                        continue;
                    };
                    if let Some(tokens) = self.tail.get(seq) {
                        hits.push((*seq, maxsim_tokens(query, tokens)));
                    }
                }
            }
            drop(guard);
        } else {
            for (seq, doc) in &self.tail {
                if dead.contains(*seq)
                    || doc.is_empty()
                    || allowed.is_some_and(|set| !set.contains(seq))
                {
                    continue;
                }
                materialization::reserve_elements::<(u64, f32)>(1)?;
                hits.push((*seq, maxsim_tokens(query, doc)));
            }
        }
        hits.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        hits.truncate(k);
        Ok(hits)
    }

    /// The bitmask one query hands to `PlaidIndex::SearchWithBitmask`.
    ///
    /// Built from the smaller side, like `CalculateFilterBitmask`:
    ///
    /// - nothing excluded (an unfiltered scan of a mirror with no tombstones):
    ///   the mask is the whole table and **no document is touched**;
    /// - a selective predicate: one lookup per admitted row;
    /// - a wide predicate (over half the table): clearing row by row is cheaper
    ///   than setting, which is the only form that visits every document.
    ///
    /// The previous form was the last case unconditionally - two hash probes per
    /// mirrored document on every query, tens of milliseconds on a large mirror.
    pub(crate) fn plaid_filter_mask(
        &self,
        docs: usize,
        dead: &common::RowBitmap,
        allowed: Option<&std::collections::HashSet<u64>>,
    ) -> index::plaid::Bitmask {
        use index::plaid::Bitmask;
        // The inverse map has to be the exact inverse of `plaid_seqs`. A missed
        // update would silently mask the wrong document, so a length mismatch
        // falls back to the linear build instead.
        let inverse =
            (self.plaid_seq_doc.len() == self.plaid_seqs.len()).then_some(&self.plaid_seq_doc);
        let Some(inverse) = inverse else {
            let mut mask = Bitmask::new(docs);
            for (doc, seq) in self.plaid_seqs.iter().enumerate() {
                if !dead.contains(*seq) && allowed.is_none_or(|set| set.contains(seq)) {
                    mask.set(doc as u32);
                }
            }
            return mask;
        };
        if dead.is_empty() && allowed.is_none() {
            return Bitmask::new_all_true(docs);
        }
        if let Some(set) = allowed {
            if set.len() <= docs / 2 {
                let mut mask = Bitmask::new(docs);
                for seq in set {
                    if dead.contains(*seq) {
                        continue;
                    }
                    if let Some(doc) = inverse.get(seq) {
                        mask.set(*doc);
                    }
                }
                return mask;
            }
        }
        let mut mask = Bitmask::new_all_true(docs);
        for seq in dead.iter() {
            if let Some(doc) = inverse.get(&seq) {
                mask.set_false(*doc);
            }
        }
        if let Some(set) = allowed {
            for (doc, seq) in self.plaid_seqs.iter().enumerate() {
                if !set.contains(seq) {
                    mask.set_false(doc as u32);
                }
            }
        }
        mask
    }
}

/// `CalculateFilterBitmask` over one chunk's document list: `true` where the
/// statement admits the row.
///
/// The memory index has `plaid_seq_doc` to answer "which document is this row"
/// in constant time; a chunk only has its own `row_ids`, so the walk is over
/// them. A chunk that holds no deleted and no filtered row returns an all-true
/// mask and touches nothing, which is the common case.
fn plaid_mask_rows(
    row_ids: &[u64],
    dead: &common::RowBitmap,
    allowed: Option<&std::collections::HashSet<u64>>,
) -> index::plaid::Bitmask {
    let mut mask = index::plaid::Bitmask::new_all_true(row_ids.len());
    if dead.is_empty() && allowed.is_none() {
        return mask;
    }
    for (doc, seq) in row_ids.iter().enumerate() {
        if dead.contains(*seq) || allowed.is_some_and(|set| !set.contains(seq)) {
            mask.set_false(doc as u32);
        }
    }
    mask
}

/// One sparse (BMP) index in the reference's two forms: sealed `seg_*.bmp`
/// chunks written with `BMPAlg::SaveToPtr`'s layout, and the memory tail.
///
/// The `SPARSE … WITH (SORTED)` hint is recorded here, but this engine's BMP
/// writer has a single build path: the hint does not change the chunk bytes.
/// It survives a restart because it is re-read from the catalog
/// (`TableMeta::sparse_stores`) when the index is rebuilt.
pub(crate) struct SparseIndex {
    pub(crate) width: storage::bmp::IdxWidth,
    /// `WITH (block_size = N)`: documents per `BlockFwd` block.
    pub(crate) block_size: usize,
    /// The catalog's `SparseStoreType` for this column.
    pub(crate) store: CatalogSparseStore,
    /// This index's chunk root, `idx_{index_id}`, when the catalog knows one.
    pub(crate) chunk_root: Option<PathBuf>,
    /// The term space declared by the column type (`SPARSE(elem,index,bound)`),
    /// or 0 when the column declares no bound. The reference sizes the BMP
    /// inverted table by the declared bound (`BMPAlg` is constructed with the
    /// column's dimension), not by the distinct terms a chunk happens to hold,
    /// and its reader walks the file without a length field: a term count that
    /// is short of the reference's shifts every following section.
    pub(crate) terms: usize,
    /// `ROW_ID -> (term, weight)` for documents not yet dumped.
    pub(crate) tail: std::collections::BTreeMap<u64, Vec<(i32, f32)>>,
    /// One mmap reader per dumped chunk, with the `ROW_ID` segment it covers.
    pub(crate) sealed: Vec<(u64, Arc<storage::bmp::BmpReader>)>,
    /// The bytes of every chunk a `seal` produced, in the order it produced
    /// them, with the segment and first document of each.
    ///
    /// The chunk file is **this image** (`BMPHandler::SaveToPtr`): a BMP index
    /// is self-describing, so the publish step writes exactly what the seal
    /// encoded instead of re-deriving it from the table's rows - a rebuild
    /// covered every row of the segment again and made two dumps' chunks
    /// overlap.
    pub(crate) pending: Vec<PendingSparseChunk>,
    /// Monotonic suffix so a later seal never overwrites an earlier spill.
    pub(crate) next_chunk: u64,
    pub(crate) tail_bytes: usize,
    /// Bumped on every tail mutation; the in-memory BMP index below is rebuilt
    /// when it lags (the reference's `BMPAlg` held by the mem index).
    pub(crate) tail_generation: u64,
    pub(crate) tail_index: std::sync::Mutex<Option<std::sync::Arc<SparseTailBmp>>>,
    /// Rows this index has *seen*, whether or not they contributed postings.
    ///
    /// A NULL (or unparseable) sparse cell writes no term, so `doc_count` is
    /// always short of the table's row count on such a table - and a coverage
    /// check based on it never agrees, which rebuilt the whole index on every
    /// query. This counter is the one the check reads: the rebuild sets it to
    /// the rows it scanned (NULL included) and the write hook bumps it per row
    /// it is handed, so it can only run ahead of the truth, never behind it.
    pub(crate) scanned_rows: usize,
    /// Set when the tail saw a replacement/out-of-order insert or a removal:
    /// the cached `tail_index` can only be extended by appending new keys in
    /// order, so such a change requires a full rebuild on the next search.
    pub(crate) tail_rebuild_needed: std::sync::atomic::AtomicBool,
}

/// The in-memory `BMPAlg` over the sparse tail, plus the `ROW_ID` of each
/// indexed document (`BMPAlg` documents are dense ids).
/// One BMP chunk a seal encoded: the `ROW_ID` segment, the image
/// (`BMPHandler::SaveToPtr`), its first document and its document count.
pub(crate) type PendingSparseChunk = (u64, Vec<u8>, u32, usize);

#[derive(Clone)]
pub(crate) struct SparseTailBmp {
    pub(crate) generation: u64,
    pub(crate) alg: index::sparse::BmpAlg,
    pub(crate) seqs: Vec<u64>,
}

/// C++ `BMPUtil::ParseBmpSearchOptions`: the per-query `MATCH SPARSE` options,
/// from the option string and the SQL `WITH (…)` clause (the latter wins, like
/// `KnnScanOptions::parse`). An `alpha`/`beta` outside `[0, 1]` is ignored,
/// exactly like the reference's warnings do.
///
/// The reference only reads `alpha`, `beta`, `use_tail` and `use_lock` here,
/// while its binder admits `alpha`, `beta`, `tail` and `threshold`: `tail` and
/// `threshold` therefore never change `BmpSearchOptions` (`tail` is a dead name
/// in the reference, `threshold` filters results elsewhere), and `use_tail` is
/// rejected before it gets here.
pub(crate) fn parse_bmp_search_options(
    with_opts: Option<&str>,
    params: &str,
) -> index::sparse::BmpSearchOptions {
    let mut options = index::sparse::BmpSearchOptions::default();
    let unit = |value: &str| -> Option<f32> {
        value
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| (0.0..=1.0).contains(v))
    };
    for source in [Some(params), with_opts].into_iter().flatten() {
        // The SQL `WITH (…)` clause is comma-separated; the SDK's option
        // string is semicolon-separated (see `knn_scan::option`).
        for part in source.split([';', ',']) {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            if key.trim().eq_ignore_ascii_case("alpha") {
                if let Some(alpha) = unit(value) {
                    options.alpha = alpha;
                }
            } else if key.trim().eq_ignore_ascii_case("beta") {
                if let Some(beta) = unit(value) {
                    options.beta = beta;
                }
            }
        }
    }
    options
}

impl SparseIndex {
    pub(crate) fn new(
        width: storage::bmp::IdxWidth,
        store: CatalogSparseStore,
        block_size: usize,
    ) -> Self {
        // Seeded from the catalog by `attach_sparse_chunk_root`.
        let next_chunk = 0u64;
        Self {
            width,
            block_size,
            store,
            chunk_root: None,
            terms: 0,
            tail: Default::default(),
            sealed: Vec::new(),
            pending: Vec::new(),
            next_chunk,
            tail_bytes: 0,
            tail_generation: 0,
            tail_index: std::sync::Mutex::new(None),
            scanned_rows: 0,
            tail_rebuild_needed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether this index covers every row of a table with `live_rows` rows.
    ///
    /// `doc_count` cannot answer that: a NULL sparse cell has no postings, so a
    /// table holding one would look incomplete forever and be rebuilt on every
    /// query. The counter the rebuild and the write hook maintain can.
    pub(crate) fn is_complete(&self, live_rows: usize) -> bool {
        self.scanned_rows >= live_rows
    }

    /// Records that the write hook handed this index one row, whether or not
    /// the row had postings to add.
    pub(crate) fn note_row(&mut self) {
        self.scanned_rows += 1;
    }

    pub(crate) fn insert(&mut self, seq: u64, doc: Vec<(i32, f32)>) {
        use std::sync::atomic::Ordering;
        let replaced = self.tail.contains_key(&seq);
        let out_of_order =
            !replaced && self.tail.keys().next_back().is_some_and(|last| seq < *last);
        if replaced || out_of_order {
            self.tail_rebuild_needed.store(true, Ordering::Relaxed);
        }
        if let Some(old) = self.tail.remove(&seq) {
            self.tail_bytes = self.tail_bytes.saturating_sub(sparse_doc_bytes(&old));
        }
        self.tail_bytes += sparse_doc_bytes(&doc);
        self.tail.insert(seq, doc);
        self.tail_generation += 1;
    }

    pub(crate) fn remove(&mut self, seq: u64) {
        use std::sync::atomic::Ordering;
        if let Some(old) = self.tail.remove(&seq) {
            self.tail_rebuild_needed.store(true, Ordering::Relaxed);
            self.tail_bytes = self.tail_bytes.saturating_sub(sparse_doc_bytes(&old));
            self.tail_generation += 1;
        }
    }

    /// Resident bytes of this sparse index that the engine can reclaim by
    /// dumping: raw tail rows + the tail's `BmpAlg` + any unpublished chunk
    /// images. Sealed readers are mapped (page cache, not heap); a reader
    /// materialized under a bounded scope is covered by that scope's budget.
    /// Returns `None` when the tail index is busy so a ledged probe does not
    /// mistake "locked" for "empty".
    pub(crate) fn memory_bytes_try(&self) -> Option<usize> {
        let mut total = self.tail_bytes;
        total = total.saturating_add(self.pending.iter().map(|p| p.1.capacity()).sum::<usize>());
        match self.tail_index.try_lock() {
            Ok(guard) => {
                if let Some(tail) = guard.as_ref() {
                    total = total.saturating_add(tail.alg.heap_bytes());
                }
            }
            Err(_) => return None,
        }
        Some(total)
    }

    /// After a dump publishes the chunk images, swap the flat reader created
    /// from `pending` bytes for a mapped reader over the published file. The
    /// flat copy otherwise stayed resident for the life of the engine.
    /// Installs one newly mapped reader over an already sealed flat reader
    /// for the same segment/first row. A failed open leaves the flat reader in
    /// place so queries never lose their current snapshot.
    pub(crate) fn install_mapped_reader(
        &mut self,
        segment: u64,
        first: u32,
        reader: Arc<storage::bmp::BmpReader>,
    ) {
        if let Some(pos) = self.sealed.iter().rposition(|(seg, existing)| {
            *seg == segment && existing.first_doc() == first && !existing.is_mapped()
        }) {
            self.sealed[pos].1 = reader;
        }
    }

    pub(crate) fn doc_count(&self) -> usize {
        self.tail.len()
            + self
                .sealed
                .iter()
                .map(|(_, r)| r.doc_count())
                .sum::<usize>()
    }

    /// Maps the chunks the catalog already lists, so a reopened index serves
    /// them instead of writing them again.
    ///
    /// Without this a rebuild put **every** row into the tail and sealed it as
    /// one more chunk beside the ones on disk: the segment then held several
    /// overlapping generations, each with its own `term_num`, and a search
    /// scored the same row more than once with different normalisations
    /// (`test_mem_bmp`: a self-query answered `[4, 4, 2, 2, 1, ...]` instead of
    /// the seven `4`s the index covers). `covered` is what the loaded chunks
    /// cover, per `ROW_ID` segment, as `[begin, end)` in segment offsets.
    ///
    /// Coverage is the **document ids the image holds**, not the span
    /// `[base_row_id, base_row_id + row_count)`: a BMP stores an entry only for
    /// a row with postings, so a `NULL` sparse cell between two stored rows
    /// leaves a hole inside that span. Recording the span made the rebuild's gap
    /// check re-index the row after such a hole, and the row then appeared twice
    /// in the results (once from the chunk, once from the seal the rebuild
    /// wrote).
    pub(crate) fn load_sealed(
        &mut self,
        chunks: &[(u64, std::path::PathBuf, u64, u64)],
    ) -> Result<(std::collections::HashMap<u64, Vec<u64>>, bool)> {
        // Sorted deduplicated row ids per segment: a BTreeSet node took ~40
        // bytes per document while this is 8, which matters for a large
        // reopened sparse index.
        let mut covered: std::collections::HashMap<u64, Vec<u64>> = Default::default();
        let mut all_loaded = true;
        for (segment, path, base_row_id, row_count) in chunks {
            let reader = if materialization::active() {
                let Ok(map) = storage::chunk_store::chunk_store().open(path) else {
                    continue;
                };
                // The reader builds flat owned tables from the mapped file
                // (roughly the encoded size plus allocator slack).
                materialization::reserve(map.len().saturating_mul(2))?;
                storage::bmp::BmpReader::from_bytes(&map, self.width)
            } else {
                storage::bmp::BmpReader::open(path, self.width)
            };
            let Ok(reader) = reader else {
                all_loaded = false;
                continue;
            };
            materialization::reserve_elements::<(u64, storage::bmp::BmpReader)>(1)?;
            materialization::reserve_elements::<[u64; 4]>(reader.doc_count().max(1))?;
            let ids = covered.entry(*segment).or_default();
            reader.for_each_doc_id(|id| ids.push(u64::from(id)));
            // A chunk whose image reports no document still covers the first
            // row its record names: the record is the minimum the reference
            // publishes, and treating it as empty would re-index that row.
            let first = base_row_id & 0xffff_ffff;
            self.sealed.push((*segment, Arc::new(reader)));
            if ids.is_empty() && *row_count > 0 {
                ids.push(first);
            }
        }
        for ids in covered.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        Ok((covered, all_loaded))
    }

    /// Dumps the memory tail into one BMP file per `ROW_ID` segment per seal.
    ///
    /// The file is *not* the published chunk: the reference's chunk is the
    /// block and it is extended by every dump that touches it (a 100 + 100 row
    /// insert into one block leaves **one** chunk of 200 rows), so the publish
    /// step rebuilds one chunk per block from the rows.
    pub(crate) fn seal(&mut self) -> Result<()> {
        if self.tail.is_empty() {
            return Ok(());
        }
        materialization::reserve_elements::<(
            u64,
            Vec<storage::bmp::SparseDoc>,
            storage::bmp::SparseDoc,
        )>(self.tail.len())?;
        #[allow(clippy::type_complexity)]
        let mut by_segment: std::collections::BTreeMap<u64, Vec<(u64, Vec<(i32, f32)>)>> =
            Default::default();
        for (seq, doc) in std::mem::take(&mut self.tail) {
            by_segment
                .entry(seq >> 32)
                .or_default()
                .push((seq & 0xffff_ffff, doc));
        }
        self.tail_bytes = 0;
        // Drop the tail's in-memory BmpAlg together with the tail itself: it
        // otherwise stayed resident until the next query noticed the stale
        // generation.
        *self.tail_index.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.tail_rebuild_needed
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.tail_generation += 1;
        for (segment, mut docs) in by_segment {
            docs.sort_by_key(|(row, _)| *row);
            let term_num = (docs
                .iter()
                .flat_map(|(_, e)| e.iter().map(|(t, _)| *t + 1))
                .max()
                .unwrap_or(0)
                .max(1) as usize)
                .max(self.terms);
            if materialization::active() {
                materialization::reserve(storage::bmp::temporary_index_bytes(
                    self.block_size,
                    &docs,
                    term_num,
                ))?;
            }
            // **Encoded in memory, not written to a file.** A BMP index is a
            // self-describing byte image, so the reader can be built from the
            // bytes the dump just produced - which is what the reference does
            // (`BMPHandler::SaveToPtr` into a `BufferObj`, queried back through
            // `LoadFromPtr`). Writing it to a `.bmp` first and mmapping it back
            // left a file the reference never writes inside `idx_{id}/seg_{n}/`
            // next to the chunk it does, which a cross-engine directory
            // comparison counted as a second chunk.
            let bytes = storage::bmp::encode_bmp(self.block_size, self.width, &docs, term_num);
            self.next_chunk += 1;
            if let Ok(reader) = storage::bmp::BmpReader::from_bytes(&bytes, self.width) {
                let first = reader.first_doc();
                let count = reader.doc_count();
                self.pending.push((segment, bytes, first, count));
                self.sealed.push((segment, Arc::new(reader)));
            }
        }
        Ok(())
    }

    /// Top-k over sealed chunks and the memory tail, skipping tombstones and
    /// applying `allowed` when provided. `options` is the query's `alpha` /
    /// `beta` / `use_tail` (`BMPUtil::ParseBmpSearchOptions`).
    pub(crate) fn search(
        &self,
        query: &[(i32, f32)],
        k: usize,
        dead: &common::RowBitmap,
        options: index::sparse::BmpSearchOptions,
        allowed: Option<&common::RowMask>,
    ) -> Result<Vec<(u64, f32)>> {
        let mut hits: Vec<(u64, f32)> = Vec::new();
        let filtered = !dead.is_empty() || allowed.is_some();
        for (segment, reader) in &self.sealed {
            materialization::reserve(reader.search_workspace_bytes(query.len(), k))?;
            materialization::reserve_elements::<(u64, f32)>(k.min(reader.doc_count()))?;
            let rows: Vec<(usize, f32)> = if filtered {
                // Filter tombstones and `allowed` inside the BMP search so
                // excluded rows never occupy top-k slots or skew `alpha`
                // early stopping.
                reader.search_filtered(query, k, options, |row| {
                    let seq = (segment << 32) | u64::from(row as u32);
                    !dead.contains(seq) && allowed.is_none_or(|mask| mask.contains(seq))
                })
            } else {
                reader.search(query, k, options)
            };
            for (row, score) in rows {
                let seq = (segment << 32) | u64::from(row as u32);
                hits.push((seq, score));
            }
        }
        // The memory segment is the reference's in-memory `BMPAlg`. It is
        // extended in place for ordinary appends; only replacements/removals
        // (which cannot be applied to block maxima incrementally) rebuild it.
        materialization::reserve_elements::<(u32, f32)>(query.len())?;
        let qv: Vec<(u32, f32)> = query.iter().map(|(t, v)| (*t as u32, *v)).collect();
        let tail_snapshot = {
            let mut guard = self.tail_index.lock().unwrap();
            if guard
                .as_ref()
                .map(|t| t.generation != self.tail_generation)
                .unwrap_or(true)
            {
                let mut incremental_ok = false;
                if !self
                    .tail_rebuild_needed
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    if let Some(tail_arc) = guard.as_mut() {
                        // Only this query holds the lock; `make_mut` avoids a
                        // clone while a previous query is still searching the
                        // snapshot, and clones safely if one is.
                        let tail = std::sync::Arc::make_mut(tail_arc);
                        let added = self.tail.len().saturating_sub(tail.seqs.len());
                        if added > 0 {
                            materialization::reserve(added.saturating_mul(64))?;
                            materialization::reserve_elements::<(u64, Vec<(u32, f32)>)>(added)?;
                        }
                        let last = tail.seqs.last().copied();
                        let add = |tail: &mut SparseTailBmp, seq: u64, doc: &Vec<(i32, f32)>| {
                            let doc32: Vec<(u32, f32)> =
                                doc.iter().map(|(t, v)| (*t as u32, *v)).collect();
                            tail.alg.add_doc(&doc32);
                            tail.seqs.push(seq);
                        };
                        if let Some(last) = last {
                            for (seq, doc) in self.tail.range((
                                std::ops::Bound::Excluded(last),
                                std::ops::Bound::Unbounded,
                            )) {
                                add(tail, *seq, doc);
                            }
                        } else {
                            for (seq, doc) in &self.tail {
                                add(tail, *seq, doc);
                            }
                        }
                        incremental_ok = tail.seqs.len() == self.tail.len();
                        if incremental_ok {
                            tail.generation = self.tail_generation;
                        }
                    }
                }
                if !incremental_ok {
                    // Each nonzero can have its own postings and forward group in
                    // addition to copies of the document. Empty documents still
                    // have sequence ids and vector headers.
                    materialization::reserve(self.tail_bytes.saturating_mul(64))?;
                    materialization::reserve_elements::<(u64, Vec<(u32, f32)>)>(self.tail.len())?;
                    let mut alg = index::sparse::BmpAlg::new(index::sparse::BMP_BLOCK_SIZE);
                    let mut seqs = Vec::with_capacity(self.tail.len());
                    for (seq, doc) in &self.tail {
                        let doc32: Vec<(u32, f32)> =
                            doc.iter().map(|(t, v)| (*t as u32, *v)).collect();
                        alg.add_doc(&doc32);
                        seqs.push(*seq);
                    }
                    alg.build();
                    *guard = Some(std::sync::Arc::new(SparseTailBmp {
                        generation: self.tail_generation,
                        alg,
                        seqs,
                    }));
                    self.tail_rebuild_needed
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
            }
            guard.clone()
        };
        if let Some(tail) = tail_snapshot.as_ref() {
            materialization::reserve(index::sparse::search_workspace_bytes(
                query.len(),
                k,
                tail.seqs.len(),
                index::sparse::BMP_BLOCK_SIZE,
            ))?;
            materialization::reserve_elements::<(u64, f32)>(k.min(tail.seqs.len()))?;
            // The memory index is a `BMPAlg` too, so `use_tail`/`beta` and
            // `search_knn_filtered` apply to its own unsealed tail exactly as
            // `bmp_search` does in the reference.
            let tail_allowed: Option<Vec<bool>> = if allowed.is_some() || !dead.is_empty() {
                materialization::reserve_elements::<bool>(tail.seqs.len())?;
                Some(
                    tail.seqs
                        .iter()
                        .map(|seq| {
                            !dead.contains(*seq) && allowed.is_none_or(|mask| mask.contains(*seq))
                        })
                        .collect(),
                )
            } else {
                None
            };
            for (doc, score) in
                tail.alg
                    .search_knn_filtered(&qv, k, options, tail_allowed.as_deref())
            {
                if let Some(seq) = tail.seqs.get(doc) {
                    hits.push((*seq, score));
                }
            }
        }
        hits.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        hits.truncate(k);
        Ok(hits)
    }
}

/// The gate one dump of one derived index holds, keyed `(table id, index id)`.
pub(crate) type DerivedDumpGate = Arc<tokio::sync::Mutex<()>>;

/// Every derived index's dump gate (`Storage::derived_dump_locks`).
pub(crate) type DerivedDumpGates = Mutex<HashMap<(u64, u64), DerivedDumpGate>>;

/// The storage layer: the catalog and the KV store.
///
/// C++: `Storage` (`src/storage/storage.cppm`) — the owner of databases,
/// tables and their metadata. The `Engine` composes it.
pub struct Storage {
    pub(crate) catalog: Catalog,
    /// Serializes checkpoints against index dumps: the block mirror rewrites
    /// `seg_0` and the index chunks, so two checkpoints would race on their
    /// files, and a dump must not publish while one runs.
    ///
    /// A checkpoint takes it for **writing**, a `DumpMemIndex` for **reading**:
    /// a bulk FLUSH has many independent indexes to seal, and serialising them
    /// behind one mutex made the wall time grow with the table count.
    pub(crate) flush_lock: Arc<tokio::sync::RwLock<()>>,
    /// Serialises whole checkpoints against each other.
    ///
    /// `flush_lock` used to do this too, which meant a checkpoint held it for
    /// the *whole* mirror rewrite. Every index dump takes `flush_lock` for
    /// reading to stay off a checkpoint's chunk publication, so a dump reached
    /// from a commit's bottom half either blocked on that write (closing the
    /// commit -> flush_lock / checkpoint -> bottom-gate cycle) or skipped, and
    /// skipping for the length of a rewrite let the unsealed tails pile up and
    /// made the next checkpoint slower still. This lock keeps two checkpoints
    /// apart; `flush_lock` now covers only the publication step, which is what
    /// the dumps actually have to exclude.
    pub(crate) checkpoint_lock: tokio::sync::Mutex<()>,
    /// One lock per `(table id, index id)`, held for the whole of a dump whose
    /// output is **derived from what is already published**.
    ///
    /// **Not every index kind needs this.** A full-text, secondary or BMP dump
    /// serialises the memory tail it takes out of the index (`claim_seal`), so
    /// two dumps of one such index cannot both own the same rows. HNSW and
    /// PLAID are the two that read the published state first - HNSW reads the
    /// memory graph's segment, PLAID reads the chunk list and the watermark
    /// derived from it - and only then write, so two concurrent dumps of one of
    /// them duplicate rows. A new kind belongs here only if its dump has that
    /// shape.
    ///
    /// `flush_lock`'s read half is what lets a bulk FLUSH seal many indexes at
    /// once, and it deliberately does **not** exclude two dumps of the *same*
    /// index. For HNSW both dumps write a chunk each, leaving the same row
    /// labelled in two chunks; `knn_scan::all_covered` decides coverage from the
    /// label **count**, so duplicates inflate it, the index looks complete, and
    /// the query answers short. For PLAID both dumps derive the same document
    /// watermark and write the rows past it, so the rows are stored twice
    /// (measured: 260 rows became 320 documents). One table covers both: an
    /// index id names one index, so it is only ever one of the two kinds.
    pub(crate) derived_dump_locks: DerivedDumpGates,
    /// The `(qualified table name, index id)` pairs a `DumpMemIndex`
    /// transaction is in flight for.
    ///
    /// The **name**, not the table id: ids are allocated per database, so the
    /// first table of `default_db` and of `db2` share id `0`, and an id pair
    /// would let a dump of one database's index block an unrelated index in the
    /// other.
    ///
    /// A **second** `DumpMemIndex` on one index is a `NoRetry` conflict in the
    /// matrix (the reference calls it `UnrecoverableError("There should be no
    /// concurrent dump txns.")`), so a background sweep overlapping a client's
    /// `DumpIndex` fails the client's statement. `claim_seal` keeps the two from
    /// taking the same rows, but it does not order the transactions.
    ///
    /// A plain set rather than another `tokio::sync::Mutex`, because a dump must
    /// not *wait*: a blocking acquire closes the cycle `dump_gate` ->
    /// `flush_lock` -> bottom gate, against a capacity dump's bottom gate ->
    /// `dump_gate` (that attempt deadlocked and was reverted). Membership is
    /// tested and inserted under one short `std::sync::Mutex` that is never held
    /// across an await, and a dump that finds the pair taken skips: its rows
    /// stay in memory, readers merge the tail, and the next round writes them.
    pub(crate) dumps_in_flight: Mutex<std::collections::HashSet<(String, u64)>>,
    /// The lifecycle mode (`Storage::current_storage_mode_`).
    pub(crate) mode: Mutex<StorageMode>,
}

/// `Storage`'s lifecycle mode.
///
/// C++: `enum class StorageMode` (`src/storage/wal/wal_manager.cppm:33-38`),
/// driven by `Storage::SetStorageMode` (`src/storage/storage_impl.cpp:805-877`).
///
/// In the reference every transition starts or stops subsystems: `InitToAdmin`
/// builds the WAL manager and the persistence layer, `AdminToReaderBottom` /
/// `AdminToWriter` build the buffer manager, the catalog, the transaction
/// manager, the memory-index tracer and the four background processors,
/// `AttachCatalog(ts)` opens a catalog snapshot bounded by a checkpoint
/// timestamp, and `RecoverMemIndex` reloads the memory indexes. This port does
/// all of that once, inside [`Engine::open_with_options`], and tears it down
/// with the `Engine`; there is no checkpoint-timestamp catalog view because the
/// catalog is read live from the `MetaStore`. Only the part a client can
/// observe is modelled here: which mode the storage is in, which transitions
/// are legal, and whether a statement may write. `storage_mode_ut.rs` records
/// this as a deliberate deviation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMode {
    /// `kUnInitialized`: nothing is open. A mutating statement is fatal, as
    /// the reference's `UnrecoverableError("Uninitialized storage mode")` is.
    UnInitialized,
    /// `kAdmin`: a cluster-management node. Reads work, user writes do not.
    Admin,
    /// `kReadable`: a follower/learner replica. Reads and cleanup run, user
    /// writes do not.
    Readable,
    /// `kWritable`: a standalone or leader node.
    Writable,
}

impl StorageMode {
    /// Whether a user write (`INSERT`/`UPDATE`/`DELETE`/`IMPORT`/DDL/
    /// `FLUSH`/`DUMP INDEX`) is allowed. The reference's operators and its
    /// checkpoint task all require exactly `kWritable`
    /// (`physical_insert_impl.cpp:117`, `background_process_impl.cpp:82`).
    pub fn accepts_writes(self) -> bool {
        matches!(self, StorageMode::Writable)
    }

    /// Whether `CLEANUP` is allowed. The reference's cleanup task runs in
    /// `kWritable` or `kReadable` (`background_process_impl.cpp:109`).
    pub fn accepts_cleanup(self) -> bool {
        matches!(self, StorageMode::Writable | StorageMode::Readable)
    }
}

impl Storage {
    /// C++ `Storage::GetStorageMode` (`storage_impl.cpp:800-803`).
    pub fn get_storage_mode(&self) -> StorageMode {
        *self.mode.lock().unwrap()
    }

    /// C++ `Storage::SetStorageMode` (`storage_impl.cpp:805-877`).
    ///
    /// The transition table is the reference's: `kUnInitialized` only moves to
    /// `kAdmin`; `kAdmin` reaches everything else; `kReadable`/`kWritable`
    /// step back to `kAdmin`, drop to `kUnInitialized`, or swap with each
    /// other. Setting the current mode again is a no-op (`Set unchanged
    /// mode`). The reference calls `UnrecoverableError` on an illegal
    /// transition; this port returns the same message as an error so an admin
    /// RPC can report it instead of aborting the process.
    pub fn set_storage_mode(&self, target: StorageMode) -> Result<()> {
        let mut mode = self.mode.lock().unwrap();
        if *mode == target {
            return Ok(());
        }
        let legal = matches!(
            (*mode, target),
            (StorageMode::UnInitialized, StorageMode::Admin)
                | (
                    StorageMode::Admin,
                    StorageMode::UnInitialized | StorageMode::Readable | StorageMode::Writable
                )
                | (
                    StorageMode::Readable,
                    StorageMode::UnInitialized | StorageMode::Admin | StorageMode::Writable
                )
                | (
                    StorageMode::Writable,
                    StorageMode::UnInitialized | StorageMode::Admin | StorageMode::Readable
                )
        );
        if !legal {
            return Err(Error::Unrecoverable(format!(
                "Attempt to set storage mode from {mode:?} to {target:?}"
            )));
        }
        *mode = target;
        Ok(())
    }
}

/// Sealed high-cardinality chunk readers with their base row id.
pub(crate) type SecondaryDiskChunks =
    Vec<(u64, Arc<storage::secondary_segment::SecondarySegmentReader>)>;
/// Sealed low-cardinality (boolean) chunk readers with their base row id.
pub(crate) type SecondaryLowChunks = Vec<(u64, Arc<storage::secondary_lowcard::LowCardReader>)>;

/// What an index-registry drop removes: one record, every record on a column,
/// or every record of the table.
///
/// The three cases are the three statements that drop an index - `DROP INDEX`,
/// `DROP COLUMN`, `DROP TABLE` - and spelling them out keeps the calls readable:
/// a pair of `Option`s made "no id and no column" read like an empty selection
/// when it actually means "the whole table".
pub(crate) enum DropScope<'a> {
    /// One catalog record (`DROP INDEX`).
    Record(u64),
    /// Every record of that kind on `column` (`DROP COLUMN`).
    Column(&'a str),
    /// Every record of that kind on the table (`DROP TABLE`).
    Table,
}

impl DropScope<'_> {
    /// The ids this scope names, given the records of one kind in `table`.
    ///
    /// `None` means "everything the registry holds": the caller has no catalog
    /// handle to resolve against (`DropScope::Table`), or the record is gone.
    pub(crate) fn ids(&self, resolve_column: impl Fn(&str) -> Vec<u64>) -> Option<Vec<u64>> {
        match self {
            Self::Record(id) => Some(vec![*id]),
            Self::Column(column) => Some(resolve_column(column)),
            Self::Table => None,
        }
    }
}

/// Secondary-index registry of one table (the reference's index metas under
/// `src/storage/catalog/meta/` plus the sealed chunk readers), keyed by
/// **index id**.
///
/// The reference's identity for a secondary index is its catalog record, not
/// its column: `MemIndex` is keyed by
/// `idx_seg|{db}|{tbl}|{index_id}|{seg}|mem_index` and holds one
/// `SecondaryIndexInMem` each, so `CREATE INDEX a (c)` and `CREATE INDEX b (c)`
/// are two tails, two chunk lists and two chunk directories. Keying the port's
/// maps by column made the two share one tail: the first dump emptied it and
/// the second index then wrote nothing (its `idx_{id}/` directory stayed
/// empty and `Cleanup` had no files to reclaim).
#[derive(Default)]
pub(crate) struct SecondaryIndexes {
    /// Changes when a build or seal mutates a shared tail; invalidates old probes.
    pub(crate) build_generation: u64,
    /// Readers must scan while the initial build is incomplete or failed.
    pub(crate) incomplete: std::collections::HashSet<u64>,
    /// A build left coverage unproven; reader reload alone cannot restore it.
    /// Cleared only after a successful full build installs its replacement.
    pub(crate) coverage_incomplete: std::collections::HashSet<u64>,
    /// Memory tails: rows written since the last chunk dump, one per index.
    ///
    /// Shared behind an `Arc` so a scan or a bulk insert can hold one index's
    /// tail across the table lock, and so the tail's own RCU handles reader /
    /// writer overlap (see `index::SecondaryIndex`).
    pub(crate) indexes: HashMap<u64, Arc<SecondaryIndex>>,
    /// The declared type of each indexed column, which fixes its ordered key
    /// domain (`ConvertToOrderedType`): a tail key is the value's
    /// order-preserving encoding, so a range scan can slice it. Recorded when
    /// the index is created and read back when the tail is dumped into a chunk.
    pub(crate) declared_types: HashMap<u64, String>,
    /// Low-cardinality (boolean) chunk readers with their base row id.
    pub(crate) low: HashMap<u64, SecondaryLowChunks>,
    /// High-cardinality (integer/varchar) PGM chunk readers.
    pub(crate) disk: HashMap<u64, SecondaryDiskChunks>,
    /// Dumped chunk metadata per index: `(base row id, row count)` — the
    /// `ChunkIndexMetaInfo` the reference stores next to each chunk.
    pub(crate) chunk_meta: HashMap<u64, Vec<(u64, usize)>>,
    /// Indexes whose memory map is a tail backed by on-disk chunks.
    pub(crate) disk_backed: std::collections::HashSet<u64>,
    /// Index ids whose sealed chunks/tail may hold a stale posting (an
    /// in-place update changed a low-cardinality column a secondary index
    /// reads). Lookups skip a stale index and fall back to decoding rows; a
    /// full rebuild clears the mark. Persisted next to the index's chunks
    /// (`idx_{id}/stale_postings`) so a restart does not trust the old chunks.
    pub(crate) stale: std::collections::HashSet<u64>,
    /// Bumped whenever a stale mark is written or a patch commit lands. A
    /// rebuild that started at an older epoch must not clear a mark that a
    /// concurrent (or still-uncommitted) patch added after its read began.
    pub(crate) patch_mark_epoch: u64,
    /// In-flight patch updates that have marked this table's indexes stale but
    /// have not finished publishing their commit yet. A rebuild must not clear
    /// the mark while any of them is still in flight.
    pub(crate) pending_patch_marks: usize,
    /// Functional indexes of this table, keyed by the expression the catalog
    /// stores as the index's column (`lower(name)`).
    pub(crate) functional: HashMap<String, FunctionalIndex>,
    /// Tails a dump has frozen but whose chunks are not registered yet.
    ///
    /// `SecondaryIndex::seal` empties the tail, and the chunk that holds its
    /// entries only becomes visible a few writes later. A reader landing in that
    /// window would see neither copy, so the dump keeps the frozen entries here
    /// and readers merge them until the chunk is registered.
    pub(crate) sealing: HashMap<u64, Vec<std::sync::Arc<index::SealedTail>>>,
}

/// Same as `#[derive(Default)]` except for the reclaim clock: a table this
/// process has not written yet is age **0**, not age "since the epoch".
///
/// `last_write_ms` starts at the process's monotonic start so the staleness
/// sweep measures idleness from when the engine opened - a table loaded from
/// disk with rows still in memory reads as freshly touched rather than infinitely
/// old, which would put every table at the head of the first sweep.
impl Default for TableEntry {
    fn default() -> Self {
        Self {
            write_batches: 0,
            staging_imports: 0,
            block_rows: None,
            pending_rows: Default::default(),
            staged_import_blocks: Default::default(),
            pending_bytes: 0,
            memindex_bytes: 0,
            unsealed_marks: Default::default(),
            last_attempt_ts: 0,
            dump_failures: 0,
            last_access_ts: 0,
            row_counter: None,
            append_totals: None,
            append_ts: None,
            append_copy: None,
            deleted_ids: None,
            deleted_set: None,
            delete_ts: None,
            segments: Default::default(),
            analyzers: Default::default(),
            imports: None,
            analyzers_by_index: Default::default(),
            analyzers_loaded: false,
            analyzers_epoch: 0,
            column_index_analyzers: Default::default(),
            comments: Default::default(),
            hnsw_mem: Default::default(),
            invalid_hnsw_coverage: Default::default(),
            hnsw_options: Default::default(),
            index_pending_bytes: Default::default(),
            hnsw_probed: false,
            hnsw_topup: false,
            sparse: Default::default(),
            mv: Default::default(),
            text: Default::default(),
            text_epoch: 0,
            text_built: Default::default(),
            built_up_to: 0,
            text_min_ts: 0,
            secondary: Default::default(),
            vector: Default::default(),
            ivf: Default::default(),
            ivf_mem: Default::default(),
            spann: Default::default(),
            spann_mem: Default::default(),
            block_index: None,
            live_rows: None,
            mirror_dirty: false,
            mirror_epoch: 0,
            mirror_rows: None,
            patches: Default::default(),
        }
    }
}

impl TableEntry {
    /// An `IMPORT` is staging rows into this table (see
    /// [`TableEntry::staging_imports`]).
    ///
    /// This is deliberately narrower than "the table has unsealed rows": a
    /// staging import has already committed, so `table_has_unsealed` is true for
    /// it too - but its rows belong to a segment it is still filling, and a
    /// chunk sealed now would split that segment's coverage. The two states are
    /// orthogonal and only this one means "do not seal yet".
    pub(crate) fn has_staging_import(&self) -> bool {
        self.staging_imports > 0
    }

    /// Appends rows to the append buffer, keeping it **ordered by row id**.
    ///
    /// The cells are placed by **column id** ([`PendingRows`]).
    ///
    /// The schema a row was written under is decided **per row**, from its row
    /// id: `schemas` maps a row's commit ts to the column order at that ts
    /// (`(ids, defaults)`), and `ts_of(seq)` says which commit produced it. That
    /// is what makes a row that committed before a `DROP COLUMN` keep its cell
    /// for the dropped column instead of having it land on the column that took
    /// the position - the defect `docs/ALTER_CHECKPOINT_RACE.md` records.
    ///
    /// The block writer, the range scans and the checkpoint all walk the buffer
    /// as the table's row order, so a batch that lands behind rows already
    /// buffered (two commits whose bottoms finished out of order) is merged in
    /// at its place instead of appended.
    pub(crate) fn buffer_rows<F, S, L>(
        &mut self,
        rows: impl IntoIterator<Item = (usize, Vec<Value>)>,
        ts_of: F,
        schema_at: S,
        live: L,
    ) where
        F: Fn(usize) -> Option<u64>,
        // `Some((ids, defaults))` for a ts; `None` when the catalog cannot
        // resolve it, and then `live` is used.
        S: Fn(u64) -> Option<Schema>,
        // The live schema's `(ids, defaults)`, for a row whose ts is unknown.
        L: Fn() -> Schema,
    {
        let mut batch: Vec<(usize, Vec<Value>, Option<u64>)> = rows
            .into_iter()
            .map(|(seq, values)| {
                let ts = ts_of(seq);
                (seq, values, ts)
            })
            .collect();
        if batch.is_empty() {
            return;
        }
        // Resolve each row's schema once per distinct ts: a batch from one
        // commit shares one, and a `COPY` carries thousands of rows.
        let mut resolved: std::collections::HashMap<u64, Option<Schema>> = Default::default();
        for (_, _, ts) in &batch {
            if let Some(ts) = ts {
                resolved.entry(*ts).or_insert_with(|| schema_at(*ts));
            }
        }
        let before = self.pending_rows.bytes();
        // Rows sharing a ts share a schema, so group before inserting: the
        // columnar buffer takes one `cell_of` per batch.
        let mut groups: std::collections::BTreeMap<Option<u64>, Vec<(usize, Vec<Value>)>> =
            Default::default();
        for (seq, values, ts) in batch.drain(..) {
            groups.entry(ts).or_default().push((seq, values));
        }
        for (ts, rows) in groups {
            // A row with no stamp (a replay rebuilt it, or the append log has
            // not recorded this batch yet) is resolved from the live schema -
            // which is what wrote it, and what the caller passed as a fallback
            // for a ts that resolves to nothing.
            let (ids, defaults) = ts
                .and_then(|ts| resolved.get(&ts).cloned().flatten())
                .unwrap_or_else(&live);
            let cell_of = |values: &[Value]| -> Vec<(u64, Value)> {
                ids.iter().copied().zip(values.iter().cloned()).collect()
            };
            // A column this row does not carry is filled from the **live**
            // default when this batch's schema has none: the row predates the
            // column (an `ADD COLUMN` after it), so its schema cannot offer the
            // value the column was created with.
            let live_pair = live();
            let default_of = |id: u64| -> Value {
                ids.iter()
                    .position(|want| *want == id)
                    .and_then(|at| defaults.get(at).cloned().flatten())
                    .or_else(|| {
                        live_pair
                            .0
                            .iter()
                            .position(|want| *want == id)
                            .and_then(|at| live_pair.1.get(at).cloned().flatten())
                    })
                    .map(|text| Value::from_literal(&default_literal(&text)))
                    .unwrap_or(Value::Null)
            };
            self.pending_rows.buffer(rows, cell_of, default_of);
        }
        self.pending_bytes += self.pending_rows.bytes().saturating_sub(before);
    }

    /// Buffers rows whose cells are already attributed to column ids.
    ///
    /// `defaults` is the **live** schema's, for the columns a row does not
    /// carry: a row written before an `ADD COLUMN` takes that column's default.
    pub(crate) fn buffer_attributed_rows(
        &mut self,
        rows: impl IntoIterator<Item = (usize, std::collections::BTreeMap<u64, Value>)>,
        ids: &[u64],
        defaults: &[Option<String>],
    ) {
        let before = self.pending_rows.bytes();
        self.pending_rows.buffer_attributed(rows, |id| {
            ids.iter()
                .position(|want| *want == id)
                .and_then(|at| defaults.get(at).cloned().flatten())
                .map(|text| Value::from_literal(&default_literal(&text)))
                .unwrap_or(Value::Null)
        });
        self.pending_bytes += self.pending_rows.bytes().saturating_sub(before);
    }

    /// Drops the buffered rows `keep` rejects.
    pub(crate) fn retain_buffered(&mut self, keep: impl FnMut(usize) -> bool) {
        let before = self.pending_rows.bytes();
        self.pending_rows.retain(keep);
        self.pending_bytes = self
            .pending_bytes
            .saturating_sub(before.saturating_sub(self.pending_rows.bytes()));
    }

    /// The memory the unsealed rows of this table hold.
    ///
    /// The reference keeps them in the block's `BufferObject`, which its buffer
    /// manager accounts for and evicts under pressure. The port has no buffer
    /// manager, so this is the number that stands in for it: the rows
    /// themselves (a `Value` per cell, plus the `String` a text cell owns) and
    /// the `seq -> position` map that indexes them.
    ///
    /// A running total, not a sum over `pending_rows`: the quota reads it on
    /// the write path, where walking a million rows would cost more than the
    /// memory it reports. Approximate by design - it is a quota input, not a
    /// byte-exact report.
    #[allow(dead_code)]
    pub(crate) fn unsealed_bytes(&self) -> usize {
        // Kept for the quota tests; the production ledger callers combine
        // `pending_unsealed_bytes()` with the journal bytes outside `tables`
        // so no patch lock is ever taken while `tables` is held.
        self.pending_unsealed_bytes()
    }

    /// The append-buffer part of the unsealed ledger, readable while the table
    /// registry lock is held without taking the journal lock.
    pub(crate) fn pending_unsealed_bytes(&self) -> usize {
        if self.pending_rows.is_empty() {
            0
        } else {
            self.pending_bytes
                + self.pending_rows.column_count() * std::mem::size_of::<Vec<Value>>()
        }
    }

    /// Records that this table's rows changed.
    ///
    /// Every site that advanced [`Self::mirror_epoch`] goes through here: they
    /// answer the same question ("the files are behind the rows"), so splitting
    /// them would let the two disagree. The age the reclaim loop ranks on is
    /// **not** stamped here - it is the table's newest append commit ts, which
    /// the append log already records (`append_ts`) and which therefore survives
    /// a restart.
    pub(crate) fn note_write(&mut self) {
        self.mirror_dirty = true;
        self.mirror_epoch += 1;
        // A write means the table has something new to dump, so a backoff from
        // an earlier failure no longer applies.
        self.dump_failures = 0;
    }

    /// Whether every unsealed mark is zero - the table has nothing to dump.
    pub(crate) fn unsealed_marks_are_empty(&self) -> bool {
        self.unsealed_marks
            .values()
            .all(|mark| mark.load(std::sync::atomic::Ordering::Relaxed) == 0)
    }

    /// How many marks are non-zero right now.
    ///
    /// The reclaim pass reads this before and after a dump: a mark that went
    /// from non-zero to zero is the one progress signal an **empty** index can
    /// still give, since its byte ledger was already zero. A count, not a bool,
    /// because two indexes may drain in one dump and only one before it.
    pub(crate) fn nonzero_unsealed_marks(&self) -> usize {
        self.unsealed_marks
            .values()
            .filter(|mark| mark.load(std::sync::atomic::Ordering::Relaxed) != 0)
            .count()
    }

    /// The mark for `index_id`, created on first use so a write hook never has
    /// to know whether a dump already registered it.
    pub(crate) fn unsealed_mark(&mut self, index_id: u64) -> &Arc<std::sync::atomic::AtomicU64> {
        self.unsealed_marks
            .entry(index_id)
            .or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)))
    }

    /// Adds `rows` to one index's unsealed count. Saturating: the mark is
    /// allowed to over-report, never to wrap.
    pub(crate) fn bump_unsealed(&mut self, index_id: u64, rows: u64) {
        self.unsealed_mark(index_id)
            .fetch_add(rows, std::sync::atomic::Ordering::Relaxed);
    }

    /// Zeroes one index's unsealed count. Called by **every** dump branch: a
    /// branch that forgets leaves the table in the candidate set forever, and
    /// the reclaim loop then spends one attempt per round on it.
    pub(crate) fn clear_unsealed(&mut self, index_id: u64) {
        if let Some(mark) = self.unsealed_marks.get(&index_id) {
            mark.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The buffered row `seq` in the **caller's** column order.
    ///
    /// The buffer is columnar, so this **materialises** the row: the cells live
    /// in one vector per column and there is no contiguous row to borrow. A
    /// caller that needs a few cells should go through
    /// [`TableEntry::buffered_row_cell`] instead.
    ///
    /// `order` is the schema the reader uses positionally, `fill` its per-column
    /// defaults. It must not be the buffer's own `all_ids()`: a retired column
    /// stays in the buffer (a checkpoint bounded before the `DROP` still has to
    /// write it), and rendering a row in that order gave `[10, 20, 30]` for a
    /// row that is `[10, 30]` in the live schema - the retired `20` occupied the
    /// surviving column's position.
    pub(crate) fn buffered_row(
        &self,
        seq: usize,
        order: &[u64],
        fill: &[Value],
    ) -> Option<Vec<Value>> {
        self.pending_rows
            .index_of(seq)
            .and_then(|k| self.pending_rows.row(k, order, fill))
    }
}

/// Per-table write bookkeeping and row-id allocation.
///
/// C++ counterpart: the runtime state behind `TableMeta` / `SegmentMeta`
/// (`src/storage/catalog/meta/`) plus the block map (`BlockIndex`,
/// `src/storage/common/block_index.cppm`). Upstream removed the older
/// `TableEntry` / `SegmentEntry` / `BlockManager` classes (PR #2722), so this
/// type stands in for their catalog-level successors, not for a single class.
pub(crate) struct TableEntry {
    /// Number of write batches (`COPY`/`INSERT`) seen by this process.
    pub(crate) write_batches: usize,
    /// Set while an `IMPORT` is staging rows into this table.
    ///
    /// "Staging", not "uncommitted": the rows are durable, but the import is
    /// still filling the segment, so an index chunk sealed now would cut it at
    /// a batch boundary.
    ///
    /// `NewTxn::Import` never consults the memory-index tracer: the rows go into
    /// the segment's blocks and `PopulateIndex` writes one chunk per index per
    /// segment at the very end, inside the transaction. The port's staging loop
    /// goes through the same per-batch index hooks an `INSERT` does, so without
    /// this flag the row-capacity trigger and the memory quota's waterlines both
    /// fire mid-import and cut an index's chunks at whichever batch boundary the
    /// reader reached (a 150k-row `COPY` produced 4 full-text chunks of
    /// 65536/24576/32768/27120 rows instead of the reference's
    /// 65536/65536/18928, and 3 BMP chunks instead of 1).
    ///
    /// Only the **append** triggers are suppressed; the rows are still fed to
    /// every index tail, so `populate_import_indexes` sees them.
    ///
    /// A count, not a flag: two `COPY`s can overlap on one table, and the first
    /// to finish must not clear the other's marker.
    ///
    /// Reclaim does **not** consult this: a staging import's committed rows are
    /// dumped like any other (see `reclaim_unsealed_until`). Only the index
    /// seal does, because that is the operation the segment shape constrains.
    pub(crate) staging_imports: usize,
    /// Row ids the C++ block mirror was written from, in block order.
    ///
    /// The mirror is a snapshot: rows appended after it was written are read
    /// from the append buffer, and rows deleted since it was written are hidden
    /// by their tombstones (`TableEntry`'s block snapshot is the Rust stand-in
    /// for the reference's per-block row ranges + delete bitmap).
    pub(crate) block_rows: Option<Arc<Vec<usize>>>,
    /// Rows a commit appended that the block **files** do not have yet.
    ///
    /// The reference's `AppendInBlock` appends to the block's `BufferObject`
    /// in the buffer manager, and the block file is written by the checkpoint
    /// (`BufferManager::Flush`), not by the commit. This is that buffer: every
    /// row the commits since the last checkpoint appended, by row id. A read
    /// merges it over the blocks, a flush writes it out and empties it.
    ///
    /// One buffer per table, inside the engine's `tables` map: every reader
    /// (and every statement on every thread) sees the same unsealed rows, the
    /// way the reference's buffer object is shared by all of its handle
    /// holders. A sealed block needs no such buffer - it is mapped (see
    /// `Context::block_maps`).
    pub(crate) pending_rows: PendingRows,
    /// Blocks an in-flight import has already written into its staging
    /// directory, by `(segment, block)`.
    ///
    /// Their column files are final; what the commit still owes them is the
    /// `version` file (its `create` ts is the commit's) and the fast rough
    /// filter. Recorded here rather than in the writer so a commit that runs
    /// after the staging loop can tell a block it must not re-encode from one
    /// whose rows are still buffered.
    pub(crate) staged_import_blocks: HashMap<(u32, u16), crate::blocks::StagedImportBlock>,
    /// The memory `pending_rows` holds, kept as a running total.
    ///
    /// The quota reads this on every write statement, and summing a million
    /// rows' strings there would put an O(rows) walk on the insert path - the
    /// exact cost this number exists to get rid of. Both mutators adjust it by
    /// the rows they add or drop.
    pub(crate) pending_bytes: usize,
    /// Bytes this table's in-memory index forms held when the process-wide
    /// total was last updated for it (see `Context::memindex_total`).
    pub(crate) memindex_bytes: usize,
    /// Per-index count of rows (or bytes) an in-memory index tail holds, so the
    /// periodic reclaim loop can ask "does this table have anything to dump?"
    /// without taking any index's own lock.
    ///
    /// Only `SecondaryIndex` (`row_count`/`approx_bytes`) and `ivf_mem` expose a
    /// lock-free count. HNSW's rows sit behind an `Arc<tokio::sync::Mutex<…>>`,
    /// the full-text tail behind a `tokio::RwLock`, and BMP / multi-vector /
    /// SPANN tails behind `std::sync::RwLock`s whose blocking `read()` must not
    /// run on a runtime worker (`AGENTS.md` §7.2). Probing them with `try_lock`
    /// is worse still: it reports "no data" exactly while a query holds the
    /// lock, which is the state a table that needs reclaiming is in.
    ///
    /// So every write hook bumps the entry and every dump branch zeroes it. The
    /// value is allowed to over-report - a stale non-zero only costs one wasted
    /// attempt, which the failure backoff absorbs - but under-reporting would
    /// leave a table in memory forever.
    pub(crate) unsealed_marks: HashMap<u64, Arc<std::sync::atomic::AtomicU64>>,
    /// When the reclaim loop last *tried* this table and the attempt released
    /// nothing, in **commit ts**. The ranking's age is measured from
    /// `max(last append ts, this)`, so a failing table recedes to the tail
    /// instead of camping at the head of the order.
    pub(crate) last_attempt_ts: u64,
    /// Consecutive failed attempts, reset by a success or a write.
    ///
    /// The backoff is exponential in this count. Refreshing `last_attempt_ms`
    /// on every failure without the counter would pin the table's age at zero
    /// and leave it at the tail forever - the starvation the counter exists to
    /// avoid, only inverted.
    pub(crate) dump_failures: u32,
    /// `(segment, offset, sealed)` of the row-id allocator.
    pub(crate) row_counter: Option<(u32, u32, bool)>,
    /// Cumulative row count after every append transaction of this table
    /// (`appends:{table}`), loaded on first use.
    pub(crate) append_totals: Option<Vec<u64>>,
    /// Commit timestamp of every append, one entry per `append_totals` entry
    /// (`append_ts:{table}`). The block mirror writes it into the block's
    /// `version` file, which is where the reference records each append's
    /// commit ts.
    pub(crate) append_ts: Option<Vec<u64>>,
    /// `1` for a **bulk** append (`COPY`/`IMPORT`, or the single append a
    /// compaction writes), `0` for an `INSERT`/`UPDATE`, one entry per
    /// `append_totals` entry (`append_copy:{table}`). It decides the null
    /// bitmap's coverage of the block the append opened.
    pub(crate) append_copy: Option<Vec<u64>>,
    /// Row ids deleted since the table was created (`dellog:{table}`), loaded
    /// on first use.
    pub(crate) deleted_ids: Option<Vec<u64>>,
    /// When this table was last read or written, on the engine's committed
    /// clock (`TxnManager::current_ts`).
    ///
    /// Reported by `SHOW TABLES` and used to rank a table by how long it has
    /// been idle. The reclaim round itself orders by unsealed bytes, not by
    /// this: what it is asked to do is free memory, and the biggest table does
    /// that fastest.
    ///
    /// A **committed** ts, not the accessing transaction's own: that one is not
    /// published until its commit lands, so a write would stamp a time no other
    /// reader can compare against, and a rolled-back one would stamp a time that
    /// never existed. `current_ts` is the newest commit this process has
    /// finished, which is exactly the clock `now_ts - last_access` is measured
    /// against. Monotonic, so a statement that reads an older snapshot after a
    /// newer one cannot move it backwards.
    pub(crate) last_access_ts: u64,
    /// [`Self::deleted_ids`] as a bitmap, so a single row's tombstone is one
    /// container lookup instead of a linear scan of the journal.
    ///
    /// A bulk `DELETE`/`UPDATE` asks `is_deleted` once per row, and the scan
    /// made that quadratic in the journal's length (a 5k-row statement against
    /// a 50k-entry journal walked 250M entries). Built lazily on the first
    /// lookup, extended by `note_deleted_ids`, dropped whenever the journal is
    /// rebuilt (`ensure_journals`).
    ///
    /// A `RoaringTreemap` rather than a hash set: the reference expresses the
    /// same information as a CRoaring bitmap (`Bitmask`, whose per-segment
    /// universes a row id's high 32 bits map onto exactly), and a `DELETE …
    /// WHERE id < n` marks a *run* - a few dozen bytes here against ~15 KB in a
    /// `HashSet`, tested once per candidate row on every indexed query.
    pub(crate) deleted_set: Option<Arc<common::RowBitmap>>,
    /// Commit timestamp of every delete, one entry per `deleted_ids` entry
    /// (`delete_ts:{table}`).
    pub(crate) delete_ts: Option<Vec<u64>>,
    /// Segments allocated by the row-id allocator, by id.
    pub(crate) segments: std::collections::BTreeMap<u32, SegmentEntry>,
    /// Full-text analyzer per column: that of its first `FULLTEXT` record by
    /// name (`CREATE INDEX … WITH (analyzer=…)`).
    pub(crate) analyzers: HashMap<String, String>,
    /// Import extent per sealed segment `(segment, rows, first create ts)`,
    /// rebuilt from the block `version` records and the segment's prefilter.
    pub(crate) imports: Option<Vec<(u32, u64, u64)>>,
    /// Analyzer per index name: two indexes on one column may differ.
    pub(crate) analyzers_by_index: HashMap<String, String>,
    /// Whether the three analyzer maps above were reconciled with the catalog.
    ///
    /// [`Self::hydrate_analyzers`] is their only writer: it fills them from the
    /// index records' `options`, and a DDL that creates or drops an index
    /// clears this flag so the next reader fills them again, as a restart does.
    pub(crate) analyzers_loaded: bool,
    /// Bumped by every DDL that clears [`Self::analyzers_loaded`].
    ///
    /// A reader that read the catalog before such a DDL committed must not
    /// mark its maps loaded, or they would miss that DDL until the next one.
    pub(crate) analyzers_epoch: u64,
    /// Every full-text index of a column, index name → analyzer, sorted by
    /// index name (`SearchDriver::GetAnalyzerName` walks exactly this shape).
    pub(crate) column_index_analyzers: HashMap<String, std::collections::BTreeMap<String, String>>,
    /// `CREATE INDEX … COMMENT '…'` per index name.
    pub(crate) comments: HashMap<String, String>,
    /// HNSW memory segment per **`(index, segment)`** (`MemIndex::hnsw_index_`).
    ///
    /// The reference keys its `MemIndex` map by `SegmentIndexMeta`, i.e. one
    /// graph per `(index_id, segment)` pair (`idx_seg|{db}|{tbl}|{index_id}|{seg}
    /// |mem_index`). Every index type is per-segment for that reason: a
    /// segment's index is dumped into its own chunk, and a query merges the
    /// chunks it needs - which is what makes a multi-segment search
    /// parallelisable. One graph per index cannot be split back into segments,
    /// so it had to be rebuilt per segment at dump time instead.
    /// `tokio::sync::Mutex`, not `std::sync::Mutex`: a batch insert awaits its
    /// bucket fan-out (a `spawn_blocking` fan-out) while holding this lock, and
    /// a `std::sync` guard is not `Send`, so the future would not be `Send` and
    /// a build could not run on a runtime worker.
    pub(crate) hnsw_mem:
        HashMap<(u64, u32), Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>>,
    /// `(dims, options)` per HNSW index id, remembered so a segment's graph can
    /// be created when its first row arrives.
    ///
    /// A graph is per `(index, segment)`, so the set of graphs is not known
    /// until the rows name their segments; this is what the write hook needs to
    /// create one without re-reading the catalog per row.
    pub(crate) hnsw_options: HashMap<u64, (usize, crate::blocks::index_chunk::HnswOptions)>,
    /// HNSW bytes buffered per index since its last dump (memindex quota).
    pub(crate) index_pending_bytes: HashMap<u64, usize>,
    /// Whether this table's HNSW indexes have been looked up in the catalog at
    /// least once, so the per-row insert hook does not scan the catalog again
    /// for a table that has none.
    pub(crate) hnsw_probed: bool,
    /// Set when the registry must be topped up from the catalog
    /// (`CREATE INDEX … USING HNSW`, a reopen). The insert hook consumes it, so
    /// a warm insert never reads the catalog.
    pub(crate) hnsw_topup: bool,
    /// Sparse (BMP) indexes per **index** id.
    pub(crate) sparse: HashMap<u64, Arc<std::sync::RwLock<SparseIndex>>>,
    /// Multi-vector indexes per **index** id.
    pub(crate) mv: HashMap<u64, Arc<std::sync::RwLock<MultiVectorIndex>>>,
    /// Full-text inverted indexes per **index** id.
    ///
    /// One `MemoryIndexer` per `TableIndexMeta`, matching
    /// `SegmentIndexMeta::GetMemIndex()`: two full-text indexes on one column
    /// have separate tails, separate chunk lists and separate chunk ids.
    pub(crate) text: HashMap<u64, SharedTextIndex>,
    /// Bumped whenever cached full-text indexes are dropped: a compaction that
    /// renumbers every row, or `drop_text_index_storage`.
    ///
    /// A build reads the rows one batch at a time and publishes when it is done,
    /// so it can straddle one of those and end up with postings that name row
    /// ids nothing owns any more. The epoch a build started at is what
    /// `Engine::publish_text_index` checks it against.
    pub(crate) text_epoch: u64,
    /// The `(text_epoch, read_ts)` each cached index was published at, per
    /// index id.
    ///
    /// A cached index is only reusable when both agree: the entry that survives
    /// a bump was built from the layout that bump retired, and one built at an
    /// older `read_ts` names rows a later merge moved.
    pub(crate) text_built: HashMap<u64, (u64, u64)>,
    /// The highest row id the table's **unsealed segment** held when every
    /// in-memory index was last known to be complete for it. `0` means "not
    /// established yet".
    ///
    /// The reference has exactly **one** unsealed segment per table: the one an
    /// `APPEND`/`UPDATE` is filling (`TableEntry::row_counter` is its
    /// `(segment, offset, sealed)`). It is not necessarily the highest-numbered
    /// segment - an `APPEND` followed by an `IMPORT` leaves the import's sealed
    /// segment above it - so "the table's last row" is the wrong figure here and
    /// the unsealed segment's own end is the right one.
    ///
    /// A build derives this without asking any index: the rows the **blocks**
    /// hold minus the rows the index's **chunks** cover is the delta it has to
    /// feed into the memory index (`recover_mem_index`'s `gap`). Feeding that
    /// delta makes the memory index hold every block row, so the watermark is
    /// the unsealed segment's highest id - the top of the appends that are about
    /// to arrive - and a writer whose batch ends at or below it needs to add
    /// nothing.
    ///
    /// **Only written when the walk could vouch for every index of the table.**
    /// The value is a promise each of them has to keep, so one it could not
    /// account for - a column that is not a decodable vector, options it cannot
    /// parse, a load that failed - leaves the table without one. Missing is the
    /// safe direction: a writer then adds a batch it may not have needed, while
    /// a wrong watermark would skip a batch and lose its entries for good.
    pub(crate) built_up_to: u64,
    /// The commit ts of the last compaction whose drops are visible. A build
    /// that read at an older ts saw the source segments, so its postings name
    /// rows the merge retired; publishing it is refused.
    pub(crate) text_min_ts: u64,
    /// Secondary indexes per **index** id with their sealed chunk readers.
    pub(crate) secondary: SecondaryIndexes,
    /// HNSW chunks loaded from the C++ block mirror, per index id (the
    /// reference's `TableIndexMeta` chain for the index, on-disk form).
    pub(crate) vector: HashMap<u64, Vec<Arc<crate::blocks::LoadedVectorIndex>>>,
    /// HNSW indexes whose rejected chunk spans make a sum of labels unreliable.
    pub(crate) invalid_hnsw_coverage: std::collections::HashSet<u64>,
    /// IVF chunks loaded from the C++ mirror, per index id.
    pub(crate) ivf: HashMap<u64, Vec<Arc<index::ivf::IvfSegment>>>,
    /// IVF memory segment per index id: rows written since the last mirror
    /// dump, merged with the sealed chunks at query time.
    pub(crate) ivf_mem: HashMap<u64, Vec<(u64, Vec<f32>)>>,
    /// spann trees per index id (`docs/SPANN_DESIGN.md`).
    ///
    /// `CREATE INDEX … USING SPANN` builds one and installs it as
    /// [`crate::spann_mem::SpannHandle::Memory`]; the first checkpoint that
    /// covers the segment publishes `chunk_{n}.idx` and swaps the handle for the
    /// mapped form (§6.4, §9.4), so after a dump - and after a restart - this
    /// map holds what the loader produced.
    pub(crate) spann: HashMap<u64, Arc<crate::spann_mem::SpannHandle>>,
    /// spann **tail** per index id: the rows inserted since the last dump, held
    /// as a live tree (`docs/SPANN_DESIGN.md` §0.0.3).
    ///
    /// An insert descends the tree and appends a code (208 B at 1536d); a query
    /// descends the same tree, so a pending row is found the way a published row
    /// is, instead of being re-scored by every KNN query. The tree splits and
    /// merges its own partitions in place, so nothing here is `O(segment)`.
    ///
    /// The bounds and the lifetime are the ones the flat candidate list had:
    ///
    /// * `max_partition_size × 64` rows trigger a dump
    ///   (`Engine::dump_spann_over_capacity`), which keeps the per-query tail
    ///   walk bounded and lets the tail answer exactly below that size;
    /// * a deleted row is tombstoned (`SpannTail::forget`); the next dump rebuilds
    ///   the segment from the column, so the tombstone only has to survive until
    ///   then;
    /// * it is memory-only. Rows the WAL replays are fed back through the same
    ///   hook (`refresh_block_mirror_extra`); rows already in a block file are not
    ///   covered by the loaded chunk and `knn_candidates` answers them through
    ///   `uncovered` - an exact scan of exactly those ids - until the next dump.
    pub(crate) spann_mem: HashMap<u64, Arc<crate::spann_mem::SpannTail>>,
    /// Block map of the C++-format mirror (C++ `BlockIndex`): block ids, row
    /// ranges and the decoded-block LRU shared with `Context::buffer`.
    pub(crate) block_index: Option<Arc<Mutex<storage::block_index::BlockIndex>>>,
    /// Live row count, maintained incrementally so the per-batch mirror check
    /// does not rescan every key. `None` means "recompute on demand".
    pub(crate) live_rows: Option<usize>,
    /// The block mirror is **behind** these rows: a commit appended or deleted
    /// something since the files were written.
    ///
    /// The reference writes a block once per append batch and never rewrites it
    /// afterwards (`BlockColumn::Append` + `SaveToFile`); a checkpoint that
    /// re-encoded an unchanged table would change bytes it leaves alone - the
    /// NULL bitmap is sized by the append window, so a rewrite from the final
    /// row set writes a different one. Keep the same rule: only a table that
    /// moved is rewritten.
    pub(crate) mirror_dirty: bool,
    /// Counts every change a reader would have to merge out of the buffer:
    /// an append, a delete, a schema/row-id rewrite. A mirror write captures it
    /// before it reads the rows and only clears `mirror_dirty` when the value is
    /// unchanged - a write that lands during the flush stays visible.
    pub(crate) mirror_epoch: u64,
    /// Rows (deleted ones included) the block files held after the last mirror
    /// write. A commit is incremental only when this count is known and this
    /// batch is the only thing that moved since: the reference appends into the
    /// blocks it wrote and leaves every other block alone, so the previous
    /// count is what tells "everything else is already on disk" apart from
    /// "another transaction reserved ids that are not".
    pub(crate) mirror_rows: Option<u64>,
    /// In-place `UPDATE` cells committed since the blocks were written, shared
    /// behind an `Arc` so a decode fan-out can read the overlay without the
    /// table registry lock. See `blocks/patch.rs`.
    pub(crate) patches: crate::blocks::PatchHandle,
}

/// One segment of a table: its id and the highest row offset ever allocated.
///
/// C++: `SegmentMeta` (`src/storage/catalog/meta/segment_meta.cppm`); the
/// removed `SegmentEntry` was its runtime counterpart.
pub(crate) struct SegmentEntry {
    pub(crate) id: u32,
    /// Number of rows in the segment (`SegmentEntry::row_count`).
    pub(crate) rows: u32,
}

/// One schema snapshot: the columns in order, and each column's default.
type Schema = (Vec<u64>, Vec<Option<String>>);

type TypedVectorCells = Vec<(usize, Vec<f32>)>;

/// The rows a commit appended that the block **files** do not have yet - the
/// reference's `BufferObject`, keyed by column id instead of by position.
///
/// Every row of a block is laid out positionally against *some* schema, and the
/// buffer holds rows written under several: an `INSERT` that committed before
/// an `ALTER TABLE … DROP COLUMN` carries a cell for the dropped column, one
/// that committed after carries a cell for the column that replaced it, and a
/// checkpoint must encode both without moving either cell into a neighbour.
/// Holding the cells under their **column id** is what makes that possible:
/// the id never changes and is never recycled (a `DROP` retires it), so a cell
/// keeps its identity across every schema change.
///
/// Three invariants:
///
/// 1. every column vector is `len()` long (a row that lacks a column gets that
///    column's default);
/// 2. `columns` holds the **live** columns plus any retired column whose cells
///    a checkpoint bounded before the `DROP` may still have to write - see
///    `retired`;
/// 3. a row's index `k` maps to row id `base_row_id + k` (see `base_row_id`).
#[derive(Default, Clone)]
pub(crate) struct PendingRows {
    /// Column id -> one cell per row, ascending by id.
    columns: std::collections::BTreeMap<u64, Vec<Value>>,
    /// Column id -> row id -> the row's vector, for the cells a WAL replay
    /// delivered **typed**.
    ///
    /// A typed frame hands the replay an `BlockValue::Embedding(Vec<f32>)`, and
    /// rendering that to `[a,b,c]` text (then parsing it back at every read)
    /// was 4.4 s of a 5.8 s apply on the L/100 sample. The cell stays in
    /// `columns` as `Value::Null` - every column vector has to keep `len()`
    /// long - and this map is the **only** copy of the vector.
    ///
    /// Keyed by row id, not by row index: a row's index moves when a batch
    /// merges behind the tail or a `retain` drops a subset, and the id does
    /// not. `Self::vector` / `Self::row` / `Self::cell` consult it, so a
    /// reader that does not know about it still sees the text it always saw;
    /// the checkpoint encoder and the vector readers ask for the `f32`s.
    vectors: std::collections::BTreeMap<u64, std::collections::BTreeMap<usize, Vec<f32>>>,
    /// Bytes `vectors` holds, so the quota's running total covers the typed
    /// cells too.
    vector_bytes: usize,
    /// `retired_at` (the DROP's commit ts) -> the column ids it retired.
    ///
    /// Their cells stay in `columns`: a checkpoint whose bound is **before**
    /// the DROP still has to write that column, and this buffer is the only
    /// copy of those cells. They are dropped once a checkpoint bounded at or
    /// after `retired_at` has run.
    retired: std::collections::BTreeMap<u64, Vec<u64>>,
    /// Row ids of the buffered rows, ascending.
    ///
    /// Not a `base_row_id + k` range: a checkpoint takes a **prefix**, so what
    /// it leaves is a suffix and a base would do - but a compaction removes the
    /// rows of the segments it merged, which are an arbitrary subset, and a
    /// segment boundary is itself a gap in the id space (`segment << 32`, with
    /// only 8,388,608 slots used per segment). The explicit list is what makes
    /// both cases one shape; it costs one `usize` per buffered row, which the
    /// rows themselves dwarf.
    row_ids: Vec<usize>,
    /// Bytes the cells hold, kept as a running total (the quota reads it on
    /// every write statement, so summing a million rows there is not an
    /// option).
    bytes: usize,
}

impl PendingRows {
    /// Number of buffered rows (0 when no column has been added yet).
    pub(crate) fn len(&self) -> usize {
        self.columns.values().next().map(Vec::len).unwrap_or(0)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes the cells hold, for the quota's running total.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes + self.vector_bytes
    }

    /// The typed vector of row id `seq` in column `col_id`, when a replay
    /// delivered that cell as `f32`s.
    ///
    /// This is the entry point the checkpoint encoder and the vector readers
    /// use: it never renders the cell to text, which is the whole point of
    /// keeping the vector typed.
    pub(crate) fn vector(&self, col_id: u64, seq: usize) -> Option<&[f32]> {
        self.vectors.get(&col_id)?.get(&seq).map(Vec::as_slice)
    }

    /// The typed vector at row index `k` (the positional form of
    /// [`Self::vector`]).
    pub(crate) fn vector_at(&self, k: usize, col_id: u64) -> Option<&[f32]> {
        let vector = self.vector(col_id, *self.row_ids.get(k)?)?;
        // The side map is the only copy of the payload; the column slot must
        // still be the placeholder the replay buffered. Checking the stored
        // column (not a row built by `row_typed`, which substitutes the
        // placeholder itself) is what catches a later write into that slot.
        debug_assert!(
            matches!(
                self.columns.get(&col_id).and_then(|cells| cells.get(k)),
                Some(Value::Null)
            ),
            "a typed vector cell must keep its Value::Null placeholder"
        );
        Some(vector)
    }

    /// Records the typed vectors a replay delivered, by row id.
    ///
    /// The cell itself is already in `columns` (as `Value::Null`): this map
    /// is the only copy of the payload, so a caller must not also store the
    /// text.
    pub(crate) fn put_vectors(
        &mut self,
        col_id: u64,
        rows: impl IntoIterator<Item = (usize, Vec<f32>)>,
    ) {
        let entry = self.vectors.entry(col_id).or_default();
        for (seq, vector) in rows {
            self.vector_bytes += vector.len() * std::mem::size_of::<f32>() + 24;
            if let Some(old) = entry.insert(seq, vector) {
                self.vector_bytes -= old.len() * std::mem::size_of::<f32>() + 24;
            }
        }
        if entry.is_empty() {
            self.vectors.remove(&col_id);
        }
    }

    /// Drops the typed cell of `(col_id, seq)`, because a write path stored
    /// that cell as a `Value` of its own.
    ///
    /// One cell must have one copy: a normal write (or a text frame) that
    /// re-buffers a row id replaces whatever the typed map held for it.
    fn forget_vector(&mut self, col_id: u64, seq: usize) {
        if self.vectors.is_empty() {
            return;
        }
        let Some(rows) = self.vectors.get_mut(&col_id) else {
            return;
        };
        if let Some(old) = rows.remove(&seq) {
            self.vector_bytes -= old.len() * std::mem::size_of::<f32>() + 24;
        }
        if rows.is_empty() {
            self.vectors.remove(&col_id);
        }
    }

    /// The text form of a typed vector, exactly what the render-then-parse
    /// replay used to put in `columns` (`txn::cell_text` -> `Value::Str`).
    pub(crate) fn vector_text(vector: &[f32]) -> Value {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(2 + 16 * vector.len());
        out.push('[');
        for (at, value) in vector.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            let _ = write!(out, "{value}");
        }
        out.push(']');
        Value::Str(out)
    }

    /// A conservative charge for the initial buffer and any growth while
    /// rendering a vector, including floats with long decimal spellings.
    pub(crate) fn vector_text_bytes(vector: &[f32]) -> usize {
        vector.len().saturating_mul(64).saturating_add(4)
    }

    /// How many columns this buffer holds (live plus not-yet-forgotten retired).
    pub(crate) fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// Every column id this buffer holds, ascending.
    #[cfg(test)]
    pub(crate) fn all_ids(&self) -> Vec<u64> {
        self.columns.keys().copied().collect()
    }

    /// Row id of the row at index `k`.
    pub(crate) fn row_id(&self, k: usize) -> usize {
        self.row_ids[k]
    }

    /// Every buffered row id, ascending.
    pub(crate) fn row_ids(&self) -> &[usize] {
        &self.row_ids
    }

    /// The borrowed stored cell of `col_id` at row index `k`, without
    /// rendering a typed side-map vector.
    pub(crate) fn raw_cell(&self, k: usize, col_id: u64) -> Option<&Value> {
        self.columns.get(&col_id)?.get(k)
    }

    /// One cell of the column `col_id` at row index `k`.
    ///
    /// The buffer is columnar; this is the accessor a single-column rebuild
    /// wants (row() materialises the table's whole width per row).
    ///
    /// A cell a replay delivered typed comes back **rendered**, because the
    /// `Value` in `columns` is only a placeholder: a caller that wants the
    /// `f32`s must ask [`Self::vector_at`] instead. The `Cow` is what says
    /// which one happened.
    pub(crate) fn cell(&self, k: usize, col_id: u64) -> Option<std::borrow::Cow<'_, Value>> {
        if let Some(vector) = self.vector_at(k, col_id) {
            return Some(std::borrow::Cow::Owned(Self::vector_text(vector)));
        }
        self.columns
            .get(&col_id)
            .and_then(|cells| cells.get(k))
            .map(std::borrow::Cow::Borrowed)
    }

    /// Read a projected cell before copying it into a PG materialization.
    pub(crate) fn read_cell<'a>(
        &'a self,
        k: usize,
        col_id: u64,
        default: Option<&'a Value>,
    ) -> Result<Option<std::borrow::Cow<'a, Value>>> {
        use crate::engine::pg_compat::materialization;
        if materialization::active() {
            if let Some(vector) = self.vector_at(k, col_id) {
                materialization::reserve(Self::vector_text_bytes(vector))?;
                return Ok(Some(std::borrow::Cow::Owned(Self::vector_text(vector))));
            }
        }
        let value = self
            .cell(k, col_id)
            .or_else(|| default.map(std::borrow::Cow::Borrowed));
        if let Some(value) = value.as_deref() {
            materialization::reserve_values([value])?;
        }
        Ok(value)
    }

    /// Index of row id `seq`, when it is buffered.
    pub(crate) fn index_of(&self, seq: usize) -> Option<usize> {
        self.row_ids.binary_search(&seq).ok()
    }

    /// One row, materialised in `order`'s column order.
    ///
    /// `order` is the schema the *caller* reads positionally - normally the
    /// table's live `ids`, with `fill` giving a column's default for the ids it
    /// names. A column `order` names but this buffer does not hold (one added
    /// after these rows) takes that default; a column the buffer holds but
    /// `order` does not name is dropped from the row, which is what makes a
    /// retired column invisible to a reader whose schema no longer has it.
    ///
    /// The buffer is columnar, so this allocates: a point read that wants a few
    /// cells should use [`Self::row_cells`] instead.
    pub(crate) fn row(&self, k: usize, order: &[u64], fill: &[Value]) -> Option<Vec<Value>> {
        if k >= self.len() {
            return None;
        }
        Some(
            order
                .iter()
                .enumerate()
                .map(|(at, id)| {
                    self.cell(k, *id)
                        .map(std::borrow::Cow::into_owned)
                        .unwrap_or_else(|| fill.get(at).cloned().unwrap_or(Value::Null))
                })
                .collect(),
        )
    }

    /// [`Self::row`] for the **checkpoint encoder**: a typed cell stays
    /// `Value::Null` in the row and comes back as `(position, f32s)` beside
    /// it.
    ///
    /// [`Self::row`] renders a typed cell to `[a,b,c]` so that a reader which
    /// knows nothing about the side map still sees what it always saw. The
    /// encoder must not pay that: it writes the `f32`s straight into the
    /// column file, and rendering them here would put the whole 4.4 s the
    /// typed buffer just saved back into the checkpoint.
    pub(crate) fn row_typed(
        &self,
        k: usize,
        order: &[u64],
        fill: &[Value],
    ) -> Option<(Vec<Value>, TypedVectorCells)> {
        if k >= self.len() {
            return None;
        }
        let mut typed = Vec::new();
        let row = order
            .iter()
            .enumerate()
            .map(|(at, id)| {
                if let Some(vector) = self.vector_at(k, *id) {
                    typed.push((at, vector.to_vec()));
                    return Value::Null;
                }
                self.columns
                    .get(id)
                    .and_then(|cells| cells.get(k))
                    .cloned()
                    .unwrap_or_else(|| fill.get(at).cloned().unwrap_or(Value::Null))
            })
            .collect();
        Some((row, typed))
    }

    /// Appends or merges a batch of rows, keeping the buffer ordered by row id.
    ///
    /// `cell_of` maps a row's `Vec<Value>` onto `(column id, value)` pairs - it
    /// is how the caller states which schema the row was written under. A
    /// column this buffer does not have yet is created and back-filled with
    /// `default_of(id)` for the rows already buffered; a row that lacks a
    /// column gets that column's default, so every vector keeps `len()` long.
    ///
    /// A batch that starts after everything buffered appends (the common case:
    /// ids are handed out in commit order); anything else merges in id order,
    /// because two commits whose bottoms finished out of order can hand over a
    /// batch behind the tail.
    pub(crate) fn buffer<F, D>(
        &mut self,
        rows: impl IntoIterator<Item = (usize, Vec<Value>)>,
        mut cell_of: F,
        mut default_of: D,
    ) where
        F: FnMut(&[Value]) -> Vec<(u64, Value)>,
        D: FnMut(u64) -> Value,
    {
        // `(row id, column id -> value)` per row, cells ascending by id.
        let mut batch: Vec<(usize, std::collections::BTreeMap<u64, Value>)> = rows
            .into_iter()
            .map(|(seq, values)| (seq, cell_of(&values).into_iter().collect()))
            .collect();
        if batch.is_empty() {
            return;
        }
        // Every column this batch mentions, plus every column already here:
        // the union is the buffer's width after the batch.
        let mut wanted: std::collections::BTreeSet<u64> = self.columns.keys().copied().collect();
        for (_, cells) in &batch {
            wanted.extend(cells.keys().copied());
        }
        // A column that appears for the first time is back-filled for the rows
        // already buffered; a column already here keeps its cells. The
        // back-fill is **charged**: those cells are in the buffer, and a batch
        // of old-schema rows followed by one new-schema row otherwise adds a
        // default per old row without reporting it, so `unsealed_bytes`
        // under-states what the buffer holds.
        let have = self.len();
        for id in &wanted {
            if !self.columns.contains_key(id) {
                let fill = default_of(*id);
                self.bytes += value_bytes(&fill) * have;
                self.columns.insert(*id, vec![fill; have]);
            }
        }
        let cols: Vec<u64> = self.columns.keys().copied().collect();
        batch.sort_by_key(|(seq, _)| *seq);
        for (seq, cells) in batch {
            let k = self.row_ids.partition_point(|held| *held < seq);
            let at_tail = k == self.row_ids.len();
            if at_tail {
                self.row_ids.push(seq);
            } else {
                self.row_ids.insert(k, seq);
            }
            for id in &cols {
                let value = cells.get(id).cloned().unwrap_or_else(|| default_of(*id));
                // Every stored cell counts, the default filled in for a column
                // the row does not mention included: it is a cell the buffer
                // now holds.
                self.bytes += value_bytes(&value);
                if at_tail {
                    self.columns.get_mut(id).unwrap().push(value);
                } else {
                    self.columns.get_mut(id).unwrap().insert(k, value);
                }
                self.forget_vector(*id, seq);
            }
        }
        debug_assert!(
            self.columns.values().all(|c| c.len() == self.len()),
            "a column vector drifted from the row count"
        );
    }

    /// Appends rows whose cells are already attributed to column ids.
    ///
    /// The replay path knows each row's frame ids, so it can state the
    /// attribution directly instead of going through a schema lookup. Columns
    /// the buffer does not have yet are created and back-filled; a row that
    /// lacks one of the buffer's columns gets `default_of(id)`.
    pub(crate) fn buffer_attributed<D>(
        &mut self,
        rows: impl IntoIterator<Item = (usize, std::collections::BTreeMap<u64, Value>)>,
        mut default_of: D,
    ) where
        D: FnMut(u64) -> Value,
    {
        let mut batch: Vec<(usize, std::collections::BTreeMap<u64, Value>)> =
            rows.into_iter().collect();
        if batch.is_empty() {
            return;
        }
        let mut wanted: std::collections::BTreeSet<u64> = self.columns.keys().copied().collect();
        for (_, cells) in &batch {
            wanted.extend(cells.keys().copied());
        }
        let have = self.len();
        for id in &wanted {
            if !self.columns.contains_key(id) {
                let fill = default_of(*id);
                self.bytes += value_bytes(&fill) * have;
                self.columns.insert(*id, vec![fill; have]);
            }
        }
        let cols: Vec<u64> = self.columns.keys().copied().collect();
        batch.sort_by_key(|(seq, _)| *seq);
        for (seq, cells) in batch {
            let k = self.row_ids.partition_point(|held| *held < seq);
            let at_tail = k == self.row_ids.len();
            if at_tail {
                self.row_ids.push(seq);
            } else {
                self.row_ids.insert(k, seq);
            }
            for id in &cols {
                let value = cells.get(id).cloned().unwrap_or_else(|| default_of(*id));
                self.bytes += value_bytes(&value);
                if at_tail {
                    self.columns.get_mut(id).unwrap().push(value);
                } else {
                    self.columns.get_mut(id).unwrap().insert(k, value);
                }
                self.forget_vector(*id, seq);
            }
        }
        debug_assert!(
            self.columns.values().all(|c| c.len() == self.len()),
            "a column vector drifted from the row count"
        );
    }

    /// Drops the rows `keep` rejects and recomputes the running total.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(usize) -> bool) {
        let rows = self.len();
        let doomed: Vec<bool> = (0..rows).map(|k| !keep(self.row_id(k))).collect();
        if !doomed.iter().any(|d| *d) {
            return;
        }
        // The surviving ids go with the surviving cells. Nothing assumes they
        // are contiguous: a compaction drops an arbitrary subset, and a segment
        // boundary is a gap in the id space anyway (`segment << 32`).
        let mut shelf = std::mem::take(&mut self.row_ids);
        let mut k = 0usize;
        shelf.retain(|_| {
            let keep = !doomed[k];
            k += 1;
            keep
        });
        self.row_ids = shelf;
        for values in self.columns.values_mut() {
            let mut k = 0usize;
            values.retain(|_| {
                let keep = !doomed[k];
                k += 1;
                keep
            });
        }
        self.bytes = self
            .columns
            .values()
            .flat_map(|cells| cells.iter())
            .map(value_bytes)
            .sum();
        // The typed cells of the rows that went: a vector whose row left the
        // buffer must not stay readable, or a later row id would answer with
        // it. Keyed by row id, so this is the same `keep` decision.
        if !self.vectors.is_empty() {
            let kept: std::collections::HashSet<usize> = self.row_ids.iter().copied().collect();
            for rows in self.vectors.values_mut() {
                rows.retain(|seq, _| kept.contains(seq));
            }
            self.vectors.retain(|_, rows| !rows.is_empty());
            self.vector_bytes = self
                .vectors
                .values()
                .flat_map(|rows| rows.values())
                .map(|v| v.len() * std::mem::size_of::<f32>() + 24)
                .sum();
        }
        debug_assert!(
            self.columns.values().all(|c| c.len() == self.len()),
            "a column vector drifted from the row count"
        );
    }

    /// Removes a column, keeping its cells for a checkpoint bounded before
    /// `retired_at` (see the type's docs).
    pub(crate) fn retire(&mut self, id: u64, retired_at: u64) {
        if !self.columns.contains_key(&id) {
            return;
        }
        self.retired.entry(retired_at).or_default().push(id);
        // The cells stay: a pre-DROP checkpoint still writes this column.
    }

    /// Drops the retired columns a checkpoint bounded at or after their
    /// `retired_at` no longer needs.
    pub(crate) fn forget_retired_before(&mut self, bound: u64) {
        let done: Vec<u64> = self
            .retired
            .range(..=bound)
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        if done.is_empty() {
            return;
        }
        for id in &done {
            self.columns.remove(id);
            // The typed cells of a column no checkpoint will write again.
            self.vectors.remove(id);
        }
        self.retired.retain(|ts, _| *ts > bound);
        self.bytes = self
            .columns
            .values()
            .flat_map(|cells| cells.iter())
            .map(value_bytes)
            .sum();
        self.vector_bytes = self
            .vectors
            .values()
            .flat_map(|rows| rows.values())
            .map(|v| v.len() * std::mem::size_of::<f32>() + 24)
            .sum();
    }

    /// Adds a column (an `ADD COLUMN` against the rows already buffered): it
    /// gets `default` for every buffered row.
    pub(crate) fn add_column(&mut self, id: u64, default: Value) {
        if self.columns.contains_key(&id) {
            return;
        }
        let rows = self.len();
        self.bytes += value_bytes(&default) * rows;
        self.columns.entry(id).or_insert(vec![default; rows]);
    }
}

thread_local! {
    /// [`READ_TS`] for a **pool thread**.
    ///
    /// A decode dispatched to the blocking pool runs on a thread with no task
    /// context, so the task-local cannot be read there. `scheduler` copies it
    /// into this thread-local before running the job (the same shape as
    /// `POOL_SESSION`), and [`read_ts`] prefers the task-local when one is set.
    static POOL_READ_TS: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// Registers one active read at `ts` in its engine's registry until dropped.
///
/// The checkpoint's patch fold needs the oldest timestamp any reader of the
/// same engine may still use: a `read_ts` below a committed patch's `ts` must
/// keep seeing the block's old cell, so that patch may not be folded into the
/// block file yet. The registry lives on [`EngineInner::active_reads`].
pub(crate) struct ActiveReadGuard {
    reads: Arc<Mutex<std::collections::BTreeMap<u64, usize>>>,
    ts: u64,
}

impl ActiveReadGuard {
    pub(crate) fn enter(
        reads: Arc<Mutex<std::collections::BTreeMap<u64, usize>>>,
        ts: u64,
    ) -> Self {
        if ts != u64::MAX {
            if let Ok(mut map) = reads.lock() {
                *map.entry(ts).or_insert(0) += 1;
            }
        }
        Self { reads, ts }
    }

    /// Wraps a read timestamp whose entry was already inserted while the
    /// caller held the registry lock (see `Engine::begin_read_snapshot`).
    pub(crate) fn from_registered(
        reads: Arc<Mutex<std::collections::BTreeMap<u64, usize>>>,
        ts: u64,
    ) -> Self {
        Self { reads, ts }
    }
}

impl Drop for ActiveReadGuard {
    fn drop(&mut self) {
        if self.ts == u64::MAX {
            return;
        }
        if let Ok(mut map) = self.reads.lock() {
            if let Some(count) = map.get_mut(&self.ts) {
                *count -= 1;
                if *count == 0 {
                    map.remove(&self.ts);
                }
            }
        }
    }
}

/// The timestamp the current statement reads at (`u64::MAX` outside one).
pub(crate) fn read_ts() -> u64 {
    // A span that has to see rows its own statement just wrote (the import's
    // in-transaction `PopulateIndex`, whose builders scan the table) sets this.
    // The async form is checked first: an import's population spawns
    // per-segment tasks, so a span that awaits is pinned as a task-local and
    // may have resumed on another thread.
    if let Ok(ts) = READ_TS_ASYNC.try_with(|ts| *ts) {
        return ts;
    }
    match READ_TS.try_with(|ts| *ts) {
        Ok(ts) => ts,
        Err(_) => POOL_READ_TS.with(|cell| cell.get()),
    }
}

tokio::task_local! {
    /// See [`with_read_ts_override_async`].
    static READ_TS_ASYNC: u64;
}

/// [`with_read_ts_override`] for a span that **awaits**.
///
/// The override has to survive the awaits inside it - an import's index
/// population spawns per-segment tasks, and each of them must read the rows at
/// this ts - so the async form pins it as a task-local instead of a
/// thread-local.
pub(crate) async fn with_read_ts_override_async<F: std::future::Future>(
    ts: u64,
    future: F,
) -> F::Output {
    READ_TS_ASYNC.scope(ts, future).await
}

/// Sets the read timestamp for the duration of `future`, as a **task local**.
///
/// The counterpart of [`with_pool_read_ts`] for a bottom half that is a task:
/// the value has to ride in the task, not the thread, or it is lost the moment
/// the task resumes elsewhere.
pub(crate) async fn with_pool_read_ts_async<F: std::future::Future>(
    ts: u64,
    future: F,
) -> F::Output {
    with_read_ts_override_async(ts, future).await
}

/// Sets [`POOL_READ_TS`] for the duration of `f` (a blocking-pool job).
pub(crate) fn with_pool_read_ts<T>(ts: u64, f: impl FnOnce() -> T) -> T {
    struct Reset(u64);
    impl Drop for Reset {
        fn drop(&mut self) {
            POOL_READ_TS.with(|c| c.set(self.0));
        }
    }
    let previous = POOL_READ_TS.with(|c| c.replace(ts));
    let _restore = Reset(previous);
    f()
}

/// Sets [`POOL_READ_TS`] for the rest of a **synchronous** call, restoring the
/// previous value on drop.
///
/// For the synchronous entry points (`select_columns`) and the tests, which run
/// a whole statement on one thread and cannot open a task-local scope there.
/// Inside an async statement the task-local is what [`read_ts`] reads, so this
/// is only the value a pool thread or an off-runtime caller sees.
pub(crate) struct ReadTsGuard(u64);

impl ReadTsGuard {
    pub(crate) fn enter(ts: u64) -> Self {
        Self(POOL_READ_TS.with(|cell| cell.replace(ts)))
    }
}

impl Drop for ReadTsGuard {
    fn drop(&mut self) {
        POOL_READ_TS.with(|cell| cell.set(self.0));
    }
}

/// Runs `f` with `ts` as the statement's read timestamp.
///
/// A task-local scope rather than a guard: tokio restores the binding when the
/// future completes, including on a panic, and it follows the statement across
/// the runtime workers it is resumed on.
pub(crate) async fn with_read_ts<T, F>(ts: u64, f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    READ_TS.scope(ts, f).await
}

tokio::task_local! {
    /// Whether the statement running in this task must report its total hit
    /// count (the request's `total_hits_count` option). Read by
    /// `operator::lower`, which builds counting `Limit`/`Top` operators.
    static TOTAL_HITS: bool;
}

/// Whether the statement running in this task asked for `total_hits_count`.
pub(crate) fn total_hits_enabled() -> bool {
    TOTAL_HITS.try_with(|want| *want).unwrap_or(false)
}

/// Runs `f` with the `total_hits_count` request flag as a **task local**.
///
/// Like [`with_read_ts`], the flag has to follow the statement across the
/// awaits it is resumed on; a thread-local would be lost on a worker hop.
pub(crate) async fn with_total_hits<T, F>(want: bool, f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TOTAL_HITS.scope(want, f).await
}

/// Per-statement caches shared by every branch of a query: the statement's read
/// timestamp is fixed, so analyzed terms, the live row population, the index
/// catalog and resolved filter masks are shared across its branches.
type TokenizedTextCache =
    std::collections::HashMap<String, std::collections::HashMap<String, Vec<String>>>;
type AnalyzerTermsCache =
    std::collections::HashMap<String, std::collections::HashMap<String, Vec<(String, u32)>>>;
type FulltextMaskCell = Arc<tokio::sync::Mutex<Option<Arc<common::RowBitmap>>>>;
type FulltextMaskCache = std::collections::HashMap<String, FulltextMaskCell>;

#[derive(Default)]
pub(crate) struct QueryCache {
    /// `tokenize_text` results keyed by `(tokenizer key, text)`, nested so a
    /// hit borrows both keys without allocating.
    tokenized_text: std::sync::Mutex<TokenizedTextCache>,
    /// `SearchDriver::analyzer_terms` results keyed by `(analyzer, text)`.
    analyzer_terms: std::sync::Mutex<AnalyzerTermsCache>,
    /// `fulltext_filter_mask` results keyed by table + canonical expression.
    ///
    /// The cell lock is only held to read or store the mask; computing happens
    /// outside it so concurrent branches never wait on each other's scan. The
    /// mask is shared behind an `Arc` so a hit is a refcount bump, not a copy.
    fulltext_masks: std::sync::Mutex<FulltextMaskCache>,
    /// `columnar_mask_rows` results keyed by table + canonical filter list,
    /// shared behind an `Arc` so a whole-filter hit is a refcount bump.
    filter_masks: std::sync::Mutex<std::collections::HashMap<String, Arc<common::RowMask>>>,
    /// Sorted live row ids per table (ascending, fixed for this statement).
    live_rows: std::sync::Mutex<std::collections::HashMap<String, Arc<Vec<usize>>>>,
    /// Base index catalog per table (without per-query full-text terms).
    catalogs:
        std::sync::Mutex<std::collections::HashMap<String, planner::index_scan::IndexCatalog>>,
    /// Resolved column tokenizer per `(table, column)`.
    column_tokenizers: std::sync::Mutex<std::collections::HashMap<String, TextTokenizer>>,
    /// Resolved `(index id, tokenizer)` for one named FULLTEXT selection.
    fulltext_records: std::sync::Mutex<std::collections::HashMap<String, (u64, TextTokenizer)>>,
    /// Loaded text index handles and tokenizer per selection.
    text_indexes:
        std::sync::Mutex<std::collections::HashMap<String, (SharedTextIndex, TextTokenizer)>>,
}

impl QueryCache {
    pub(crate) fn cached_text(&self, tokenizer: &TextTokenizer, text: &str) -> Option<Vec<String>> {
        self.tokenized_text
            .lock()
            .ok()?
            .get(tokenizer.cache_key())?
            .get(text)
            .cloned()
    }

    pub(crate) fn store_text(&self, tokenizer: &TextTokenizer, text: &str, terms: &[String]) {
        if let Ok(mut map) = self.tokenized_text.lock() {
            map.entry(tokenizer.cache_key().to_owned())
                .or_default()
                .insert(text.to_owned(), terms.to_vec());
        }
    }

    pub(crate) fn cached_column_tokenizer(&self, key: &str) -> Option<TextTokenizer> {
        self.column_tokenizers.lock().ok()?.get(key).cloned()
    }

    pub(crate) fn store_column_tokenizer(&self, key: String, tokenizer: TextTokenizer) {
        if let Ok(mut map) = self.column_tokenizers.lock() {
            map.insert(key, tokenizer);
        }
    }

    pub(crate) fn cached_fulltext_record(&self, key: &str) -> Option<(u64, TextTokenizer)> {
        self.fulltext_records.lock().ok()?.get(key).cloned()
    }

    pub(crate) fn store_fulltext_record(&self, key: String, record: (u64, TextTokenizer)) {
        if let Ok(mut map) = self.fulltext_records.lock() {
            map.insert(key, record);
        }
    }

    pub(crate) fn cached_text_index(&self, key: &str) -> Option<(SharedTextIndex, TextTokenizer)> {
        self.text_indexes.lock().ok()?.get(key).cloned()
    }

    pub(crate) fn store_text_index(&self, key: String, entry: (SharedTextIndex, TextTokenizer)) {
        if let Ok(mut map) = self.text_indexes.lock() {
            map.insert(key, entry);
        }
    }

    pub(crate) fn cached_analyzer_terms(
        &self,
        analyzer: &str,
        text: &str,
    ) -> Option<Vec<(String, u32)>> {
        self.analyzer_terms
            .lock()
            .ok()?
            .get(analyzer)?
            .get(text)
            .cloned()
    }

    pub(crate) fn store_analyzer_terms(&self, analyzer: &str, text: &str, terms: &[(String, u32)]) {
        if let Ok(mut map) = self.analyzer_terms.lock() {
            map.entry(analyzer.to_owned())
                .or_default()
                .insert(text.to_owned(), terms.to_vec());
        }
    }

    pub(crate) fn fulltext_mask_cell(
        &self,
        key: &str,
    ) -> Arc<tokio::sync::Mutex<Option<Arc<common::RowBitmap>>>> {
        let mut map = self
            .fulltext_masks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    pub(crate) fn cached_filter_mask(&self, key: &str) -> Option<Arc<common::RowMask>> {
        self.filter_masks.lock().ok()?.get(key).cloned()
    }

    pub(crate) fn store_filter_mask(&self, key: String, mask: Arc<common::RowMask>) {
        if let Ok(mut map) = self.filter_masks.lock() {
            map.insert(key, mask);
        }
    }

    pub(crate) fn cached_live_rows(&self, table: &str) -> Option<Arc<Vec<usize>>> {
        self.live_rows.lock().ok()?.get(table).cloned()
    }

    pub(crate) fn store_live_rows(&self, table: &str, rows: Arc<Vec<usize>>) {
        if let Ok(mut map) = self.live_rows.lock() {
            map.insert(table.to_owned(), rows);
        }
    }

    pub(crate) fn cached_catalog(&self, key: &str) -> Option<planner::index_scan::IndexCatalog> {
        self.catalogs.lock().ok()?.get(key).cloned()
    }

    pub(crate) fn store_catalog(&self, key: &str, catalog: planner::index_scan::IndexCatalog) {
        if let Ok(mut map) = self.catalogs.lock() {
            map.insert(key.to_owned(), catalog);
        }
    }
}

tokio::task_local! {
    /// The per-statement [`QueryCache`]. Scoped by `execute_stmt`, so a search
    /// statement's branches share one cache and the next statement starts
    /// empty.
    static QUERY_CACHE: Arc<QueryCache>;
}

/// The current statement's cache, if one is active.
pub(crate) fn query_cache_handle() -> Option<Arc<QueryCache>> {
    QUERY_CACHE.try_with(Arc::clone).ok()
}

/// Runs `f` with a fresh per-statement [`QueryCache`].
pub(crate) async fn with_query_cache<T, F>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    QUERY_CACHE.scope(Arc::new(QueryCache::default()), f).await
}

/// Runs `f` under an already-created [`QueryCache`] (used when a branch runs
/// on its own task and has to inherit the parent statement's cache).
pub(crate) async fn with_query_cache_handle<T, F>(cache: Arc<QueryCache>, f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    QUERY_CACHE.scope(cache, f).await
}

/// How many times a statement re-runs after a retryable conflict
/// (`QueryContext::QueryStatement` loops without a bound; this only stops a
/// statement that conflicts with itself).
pub(crate) const RETRY_LIMIT: usize = 1000;

/// Decoded rows paired with their row ids (the executor's scan unit).
pub(crate) type TableRows = Vec<(usize, Vec<Value>)>;

pub(crate) fn value_bytes(v: &Value) -> usize {
    match v {
        Value::Str(s) => s.len() + 24,
        Value::Embedding { bytes, .. } => bytes.len() + 24,
        _ => 24,
    }
}

/// `BlockId` → the block's symbol object, and the rewrite generation per id.
///
/// **This is not a mapping cache.** A `MappedBlock` holds `MappedFile`
/// handles, whose mapping lifetime, dedup and reclaim belong to
/// `storage::mapped` (`docs/MAP_MANAGER_PLAN.md` §3.0): that layer keys by
/// `(dev, ino)`, holds one VMA per file and decides what to give back, per
/// table. What is left here is the part only the engine can answer - *which
/// block object is `BlockId`* - and the part only the write path can answer -
/// *has this id been rewritten since a reader started opening it*.
///
/// The two layers cannot be one: a `BlockId` maps to **two inodes at once**
/// while a rewrite is in flight. A reader that started before it holds the old
/// `MappedBlock` (old inode) while a new reader needs the new one, so the
/// mapping table has both objects and this map has only the newest symbol. A
/// table keyed by `BlockId` cannot express that, which is the whole reason
/// `generations` exists.
///
/// So an entry leaves for exactly two reasons: its block was rewritten or
/// deleted (`remove` / `retain_table`), or nothing. There is no budget and no
/// clock hand - unmapping is a reclaim decision about a *table*, made one layer
/// down, and the address space an idle block holds is already bounded there by
/// `IDLE_MAPPING_LIMIT`.
pub(crate) struct BlockMapCache {
    entries: std::collections::HashMap<storage::format::BlockId, CachedBlock>,
    /// One counter per block that has ever been rewritten, bumped **after** the
    /// new files land.
    ///
    /// A reader maps a block outside this lock (the open is I/O), so it can be
    /// holding a directory that a writer replaces underneath it. Comparing the
    /// generation it started from with the one found when it inserts is what
    /// stops that mapping - a version file and column bodies from two different
    /// writes - from being cached and served forever. Without it a rewrite
    /// could be invisible to the live process until the next restart, while the
    /// files on disk were already correct.
    ///
    /// It matters **more** now that entries are no longer evicted: a bad entry
    /// used to live until the next eviction, and there are no more evictions.
    generations: std::collections::HashMap<storage::format::BlockId, u64>,
}

struct CachedBlock {
    block: Arc<MappedBlock>,
}

impl BlockMapCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            generations: std::collections::HashMap::new(),
        }
    }

    /// The generation `id` is at: a reader that mapped the block under this
    /// value may cache it, one that mapped it under an older value must not.
    pub(crate) fn generation(&self, id: &storage::format::BlockId) -> u64 {
        self.generations.get(id).copied().unwrap_or(0)
    }

    /// Marks `id` as rewritten: bumps its generation and drops the symbol the
    /// cache holds, so the next read resolves the files the write just landed.
    ///
    /// Called **after** the files are written: a reader that opened the
    /// directory while the write was in flight discovers the bump when it tries
    /// to insert and re-opens instead of caching a half-written block.
    pub(crate) fn bump_generation(&mut self, id: storage::format::BlockId) -> u64 {
        let next = self.generations.entry(id).or_insert(0);
        *next += 1;
        let next = *next;
        self.remove(&id);
        next
    }

    /// The symbol for `id`, if the process already holds one.
    pub(crate) fn get(&mut self, id: &storage::format::BlockId) -> Option<Arc<MappedBlock>> {
        self.entries.get(id).map(|entry| entry.block.clone())
    }

    /// Installs `block` unless another reader got there first, and returns the
    /// symbol the process keeps.
    ///
    /// First writer wins because both readers opened the same inode: the
    /// second `Arc` would wrap the same mapping a second time, and two symbols
    /// for one block would diverge on the next `retain_table`. The caller's own
    /// `block` is still valid when it loses - it just is not the one cached.
    pub(crate) fn insert(
        &mut self,
        id: storage::format::BlockId,
        block: Arc<MappedBlock>,
    ) -> Arc<MappedBlock> {
        match self.entries.entry(id) {
            std::collections::hash_map::Entry::Occupied(existing) => existing.get().block.clone(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(CachedBlock {
                    block: block.clone(),
                });
                block
            }
        }
    }

    pub(crate) fn remove(&mut self, id: &storage::format::BlockId) -> Option<Arc<MappedBlock>> {
        self.entries.remove(id).map(|entry| entry.block)
    }

    /// Drops every symbol of one table: its block files were rewritten,
    /// compacted or deleted, so the ids no longer name the same blocks.
    ///
    /// The underlying mappings are released separately, by the table-level
    /// reclaim one layer down (`storage::mapped::unmap_idle_of`) - a symbol
    /// going away does not have to unmap anything, it only means the next read
    /// resolves the block again.
    pub(crate) fn retain_table(&mut self, table_id: u64) {
        self.entries.retain(|id, _| id.table_id != table_id);
        // A table that is being dropped (or rebuilt under new block ids) has no
        // generation worth remembering.
        self.generations.retain(|id, _| id.table_id != table_id);
    }

    /// How many block symbols the process holds. Read by tests and by nothing
    /// on the hot path - `SHOW BUFFERS` reports the mapping count instead
    /// (`docs/MAP_MANAGER_PLAN.md` §3.2).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn blocks(&self) -> impl Iterator<Item = &Arc<MappedBlock>> {
        self.entries.values().map(|entry| &entry.block)
    }
}

/// Engine-wide runtime state.
///
/// C++: `InfinityContext` (`src/storage/infinity_context.cppm`) — the shared
/// configuration, buffer manager and service handles. `Engine` composes it
/// instead of owning these fields directly.
pub(crate) struct Context {
    /// `BlockId` → the block's symbol object, plus the rewrite generation per
    /// id. Not a mapping cache: the mappings behind it are owned and bounded by
    /// `storage::mapped` (`docs/MAP_MANAGER_PLAN.md` §3.0). An entry goes when
    /// the block is rewritten or its table is dropped or rebuilt
    /// (`Engine::drop_block_maps`); there is no budget eviction.
    pub(crate) block_maps: Mutex<BlockMapCache>,
    /// The budget the block mappings and the decoded HNSW chunks are each held
    /// to (`memindex_memory_quota` for the dump trigger is separate). Built in
    /// at 8 GiB; `[buffer] buffer_manager_size` sets it (`Engine::
    /// set_buffer_budget`). It is the lever a deployment uses to cap the page
    /// cache the engine itself asks for; the process ceiling in `memory.rs` is
    /// what covers everything else.
    pub(crate) buffer_budget: std::sync::atomic::AtomicUsize,
    /// Mappings served from the shared map, and mappings opened for a block
    /// it did not hold: `SHOW VARIABLE memory_cache_miss` reports the ratio.
    pub(crate) block_map_hits: std::sync::atomic::AtomicU64,
    pub(crate) block_map_misses: std::sync::atomic::AtomicU64,
    /// session/global configuration set via `SET CONFIG …`
    pub(crate) config: Mutex<HashMap<String, String>>,
    /// Serialises `reclaim_unsealed_memory` rounds (both periodic and RSS-pressure
    /// triggered) so concurrent writers do not dump the same tables twice.
    pub(crate) unsealed_reclaim_lock: tokio::sync::Mutex<()>,
    /// Test-only probe: `(concurrent dumps in flight, peak so far)`.
    ///
    /// The reclaim fan-out is unbounded, and "is it actually parallel" cannot be
    /// asserted from outside - a serial loop and a fan-out produce the same
    /// chunks. The probe is set by a test and incremented inside `dump_table`,
    /// so a peak above 1 is the proof.
    #[cfg(test)]
    pub(crate) dump_probe: std::sync::Mutex<
        Option<(
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
        )>,
    >,
    /// Process RSS ceiling (`0` = unset). The cleanup pass reads it and, when
    /// the process is over it, gives the mapped pages back instead of waiting
    /// for an index to go idle - the difference between a slow query and an OOM
    /// kill under a container limit.
    pub(crate) memory_limit: std::sync::atomic::AtomicU64,
    /// When the pressure was last measured, and what it was: the write path asks
    /// on every statement, and the measurement is a file read on Linux / a `ps`
    /// fork on macOS.
    pub(crate) memory_checked_at: std::sync::atomic::AtomicU64,
    pub(crate) memory_pressure_level: std::sync::atomic::AtomicU8,
    /// The cgroup generation that level was measured under
    /// (`memory::cgroup_generation`). A limit an orchestrator added or changed
    /// invalidates it, so the next ask measures again instead of reusing a
    /// number that belongs to the old ceiling.
    pub(crate) memory_ceiling_generation: std::sync::atomic::AtomicU64,
    /// Governor passes that ran, and the bytes they released: the only way to
    /// tell "the ceiling held" from "the ceiling was never reached".
    pub(crate) memory_reclaim_passes: std::sync::atomic::AtomicU64,
    pub(crate) memory_reclaimed_bytes: std::sync::atomic::AtomicU64,
    /// Build the **first** chunk of a spann segment on the background task
    /// instead of inside the checkpoint that needs it. Off by default: a
    /// synchronous build makes the index readable on the next statement, an
    /// asynchronous one leaves the segment on its memory tree (or the exact
    /// scan) until the task publishes the chain. A `CREATE INDEX` that already
    /// has rows still builds inline - it is the statement's own work.
    pub(crate) spann_async_build: std::sync::atomic::AtomicBool,
    /// Bytes the `PageTree` of a delta checkpoint may cache (clean pages).
    pub(crate) spann_page_budget: std::sync::atomic::AtomicUsize,
    /// Bytes of **dirty** pages a delta checkpoint may hold. A dirty page cannot
    /// be evicted - its bytes are the output - so this is what bounds the delta;
    /// when it is spent the remaining rows go back to the tail and the next
    /// checkpoint publishes them.
    pub(crate) spann_dirty_budget: std::sync::atomic::AtomicUsize,
    /// Bytes every in-memory index form holds right now, kept by delta.
    ///
    /// The quota check used to walk every table and lock every index, so a
    /// batch paid O(all tables × indexes) just to ask "am I over?". The number
    /// is now maintained where it changes (appends, dumps, seals, drops) and
    /// recomputed in full at each checkpoint to correct any drift; a read is
    /// one atomic load.
    pub(crate) memindex_total: std::sync::atomic::AtomicUsize,
    /// `[storage] mem_index_capacity`: rows an in-memory index may hold before
    /// it is dumped into a sealed segment (the reference's
    /// `Config::MemIndexCapacity()`). `0` disables the row trigger.
    pub(crate) memindex_capacity: std::sync::atomic::AtomicUsize,
    /// `[storage] flush_dumps_mem_index`: `FLUSH DATA` also dumps every memory
    /// index into its chunk. Off by default, because the reference's
    /// `PhysicalFlush` only runs a checkpoint and the cross-engine byte gates
    /// compare directories after `flush_data()`.
    pub(crate) flush_dumps_mem_index: std::sync::atomic::AtomicBool,
    /// Commit ts before which no reclaim round may start, because the last one
    /// released nothing.
    pub(crate) unsealed_backoff_until: std::sync::atomic::AtomicU64,
    /// Set when a reclaim pass should run ahead of the next periodic tick.
    ///
    /// `admit_statement` sets it for a statement that measured between `high`
    /// and `critical`: the statement is admitted, and the governor is told to
    /// reclaim on its next tick rather than waiting for the live figure to cross
    /// `high` a second time. An external request (an operator, a test) may set
    /// it too. `reclaim_memory` takes it as "reclaim", regardless of what the
    /// measured figure says.
    pub(crate) unsealed_reclaim_requested: std::sync::atomic::AtomicBool,
    /// How many periodic checkpoints have completed, bumped by `storage_chain`.
    ///
    /// The dump runs on its **own** chain so a long one cannot hold up the WAL
    /// timer, but it must still follow a checkpoint rather than race it. This
    /// counter is what it waits on: the dump marks the value it has seen and
    /// only dumps once a newer one appears.
    pub(crate) checkpoints_completed: std::sync::atomic::AtomicU64,
    /// Per-index recall monitors (§11.3 item 4), keyed by table **and** catalog
    /// index id: an id is unique within a table, not across the engine, so keying
    /// on it alone let two tables with an index of the same id share one target,
    /// one latency budget and one width.
    ///
    /// Sampling is on; the state is in memory because a target is a policy, not a
    /// property of the data (a restart re-learns in a few sampled queries).
    pub(crate) recall: std::sync::Mutex<
        std::collections::HashMap<
            crate::engine::recall::RecallKey,
            crate::engine::recall::RecallMonitor,
        >,
    >,
    /// Object store backing the C++-format data files (`storage_type =
    /// "minio"`). `None` keeps everything on the local disk.
    pub(crate) object_store: Mutex<Option<Arc<storage::s3::S3Client>>>,
    /// The decoded HNSW chunk budget (built in at 8 GiB; the reference's
    /// `[buffer] buffer_manager_size` is accepted but ignored). Loaded graphs
    /// beyond it are evicted, and a scan that no longer sees full label
    /// coverage falls back to the exact scan.
    pub(crate) hnsw_budget: std::sync::atomic::AtomicUsize,
    /// Per-index spann counters behind `SHOW INDEX` (§16.4), keyed by catalog
    /// index id. They outlive the tree on purpose: every dump drops and rebuilds
    /// it, and a counter that resets on a dump cannot answer what a query costs.
    pub(crate) spann_stats:
        Mutex<std::collections::HashMap<u64, Arc<crate::spann_mem::SpannStats>>>,
    /// `max_open_chunks_per_index` (§18): once a segment has more live chunks
    /// than this, an optimize pass folds them into one. Built in at 6 like the
    /// reference's default - a knob rather than a constant so a test can force a
    /// compaction with two dumps.
    pub(crate) max_open_chunks_per_index: std::sync::atomic::AtomicUsize,
    /// Rows a PLAID mirror chunk accumulates before a dump starts a new file
    /// (`blocks::index_chunk::PLAID_CHUNK_TARGET_ROWS` by default).
    ///
    /// A write-path knob, not an index option: it decides how many
    /// `chunk_{n}.idx` files a mirror keeps and therefore what the loader has to
    /// merge. Not part of the catalog record - that serialization is the
    /// reference's - so it is process configuration, and a test sets it to force
    /// a second chunk out of a small table.
    pub(crate) plaid_chunk_target_rows: std::sync::atomic::AtomicUsize,
    /// Bytes of appended-but-unsealed rows the writer may hold before it
    /// checkpoints by itself (`TableEntry::pending_bytes`).
    ///
    /// The reference bounds this with the buffer manager, whose flush is driven
    /// by the periodic trigger - a timer, not a row or byte count. An import that
    /// outruns the timer therefore holds the whole table: measured at 400k x
    /// 1536d the writer's RSS reached 8.6 GiB for a 2.3 GiB column, because no
    /// checkpoint ran while the batches were flying in. This is the missing
    /// bound, and it belongs to the write path - the only thing that knows it is
    /// outrunning the timer.
    pub(crate) pending_budget: std::sync::atomic::AtomicUsize,
    /// One notification per full-text index a write is building out of the
    /// bottom half, keyed `(table, index id)`.
    ///
    /// A second writer that needs the same index waits on this instead of
    /// building it too. Removing the entry is the "build finished" signal, so a
    /// waiter that arrives after it simply finds the cached index.
    /// One index-builder gate per table, held by the pass a write runs after its
    /// bottom half.
    ///
    /// **One builder per table**: the append whose bottom half finishes first
    /// takes the gate and runs every index hook for its batch; a concurrent
    /// append of the same table waits here, so the two apply in commit order and
    /// only one of them is inside the index code at a time.
    pub(crate) index_builder_gates:
        Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// `query_count` global/session variable: statements executed so far.
    pub(crate) query_count: std::sync::atomic::AtomicU64,
    /// `connected_timestamp` session variable: when the engine was opened.
    pub(crate) connected_at: String,
    /// Commit timestamp of the last cleanup (`BGTaskProcessor::last_cleanup_ts_`,
    /// `src/storage/bg_task/background_process.cppm:53-65`). The cleanup
    /// trigger skips a tick when nothing committed since
    /// (`periodic_trigger_impl.cpp:48-59`).
    pub(crate) last_cleanup_ts: std::sync::atomic::AtomicU64,
}

/// The engine: catalog + transaction manager + KV store + a Tokio runtime.
/// A cheap owned handle to the engine state. Cloning the handle keeps the
/// same `EngineInner` alive, so an admitted statement can move a handle into
/// an owned task even when the caller only borrowed `&Engine`.
pub struct Engine {
    pub(crate) inner: Arc<EngineInner>,
    /// Shared slot holding `Weak<EngineInner>` for `engine_handle` / background
    /// tasks. Kept outside `EngineInner` so `EngineInner` has no recursive
    /// `Weak<EngineInner>` field (which would make its auto-trait check cyclic).
    pub(crate) self_weak: Arc<Mutex<std::sync::Weak<EngineInner>>>,
}

impl std::ops::Deref for Engine {
    type Target = EngineInner;

    fn deref(&self) -> &EngineInner {
        &self.inner
    }
}

impl Engine {
    /// A new handle to the same engine state (not a second open).
    pub(crate) fn clone_owned(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            self_weak: Arc::clone(&self.self_weak),
        }
    }

    /// A weak handle background tasks can upgrade to an owned `Engine`.
    pub(crate) fn weak_ref(&self) -> EngineRef {
        EngineRef {
            inner: Arc::downgrade(&self.inner),
            slot: Arc::clone(&self.self_weak),
        }
    }
}

/// Weak handle for background/trigger tasks. Upgrading creates an owned
/// `Engine` handle sharing the same inner state and `self_weak` slot.
#[derive(Clone)]
pub(crate) struct EngineRef {
    inner: std::sync::Weak<EngineInner>,
    slot: Arc<Mutex<std::sync::Weak<EngineInner>>>,
}

impl EngineRef {
    pub(crate) fn upgrade(&self) -> Option<Engine> {
        self.inner.upgrade().map(|inner| Engine {
            inner,
            self_weak: Arc::clone(&self.slot),
        })
    }
}

/// `(db_id, table_id, column_id)`: the key of a column's codebook and its
/// initialization exclusion.
pub(crate) type CodebookKey = (u64, u64, u64);

#[doc(hidden)]
pub struct EngineInner {
    /// Physical IDs withheld from reads, allocation and cleanup until the
    /// next startup can resolve an interrupted COPY. A rename keeps the IDs.
    pub(crate) deferred_imports: std::sync::OnceLock<HashMap<(u64, u64), Vec<u32>>>,
    /// Catalog + KV store (the reference's `Storage`).
    pub(crate) storage: Storage,
    pub(crate) txn: TxnManager,
    /// the engine's data directory (root of the C++-format block mirror)
    pub(crate) dir: PathBuf,
    /// C++ `Config::SnapshotDir()`: one directory per snapshot name.
    pub(crate) snapshot_dir: PathBuf,
    /// Resolved at open for snapshot file access and shared name reservations.
    pub(crate) snapshot_root: PathBuf,
    /// The persistence layer (`PersistenceManager`), when this engine publishes
    /// its data files through `pm|object|` instead of leaving `data/` private
    /// (`EngineOptions::object_dir`).
    pub(crate) persistence: Option<std::sync::Arc<storage::persistence::PersistenceManager>>,
    /// Bumped when `optimize_indexes` runs: a `DumpMemIndex` staged before the
    /// optimize cannot commit after it (the reference's index meta version).
    pub(crate) index_epoch: std::sync::atomic::AtomicU64,
    /// The ts every table's **block mirror** has written its rows at or below,
    /// or `0` when this process has not checkpointed since it opened.
    ///
    /// The frame a checkpoint appends covers what the KV store holds
    /// (`synced`), which is a different floor from the rows: rows live in the
    /// block mirror, and a commit that lands while that mirror runs is in the
    /// SST and in no block. `CLEANUP` prunes sealed WAL segments by the frame,
    /// so it has to respect this floor too - the rows a crash left in the log
    /// are only replayed into the buffer at open, and stay there until the next
    /// mirror writes them (`TxnManager::drop_sealed_wal_up_to`).
    pub(crate) mirrored_ts: std::sync::atomic::AtomicU64,
    /// The `read_ts` every live statement of this engine is reading at, one
    /// reference count per timestamp. The checkpoint's patch fold caps at the
    /// oldest one: a reader below a committed patch's `ts` must still see the
    /// block's old cell, so that patch may not be folded into the file yet.
    pub(crate) active_reads: Arc<Mutex<std::collections::BTreeMap<u64, usize>>>,
    /// Per-table replay-floor cap persisted when a checkpoint left patch
    /// cells unfolded: WAL patch frames above this floor must stay replayable.
    pub(crate) patch_replay_floors: Mutex<HashMap<String, u64>>,
    /// Per-table newest patch revision per row id, persisted beside the table
    /// blocks so PostgreSQL `xmin` keeps distinguishing a pre-patch locator
    /// after the journal cell has been folded into the block file.
    pub(crate) patch_row_revisions: Mutex<HashMap<String, HashMap<u64, u64>>>,
    /// Per-table lock serialising tiny patch sidecar/marker file operations
    /// outside the global `tables` mutex (so object-store I/O never stalls
    /// unrelated tables or query decoding).
    pub(crate) patch_io_locks: Mutex<HashMap<String, Arc<std::sync::Mutex<()>>>>,
    /// Trained `PQ`/`IVFPQ` multivector codebooks, keyed by
    /// `(db_id, table_id, column_id)`. The sidecar file is authoritative; this
    /// is a read-through cache shared by every block encode/decode path.
    pub(crate) multivector_codebooks:
        Mutex<HashMap<(u64, u64, u64), Arc<storage::definition::multivector::MultiVectorCodebook>>>,
    /// One exclusion per `(db_id, table_id, column_id)` held across a trained
    /// codebook's lookup, training and sidecar save.
    ///
    /// The whole initialization runs inside a blocking-pool job (block writes
    /// and import staging encode there), so a contended wait parks a pool
    /// thread, never a runtime worker. A `std::sync::Mutex` is used because the
    /// encoder that owns the section is synchronous; the guard is never held
    /// across an `.await`.
    pub(crate) multivector_codebook_locks: Mutex<HashMap<CodebookKey, Arc<std::sync::Mutex<()>>>>,
    /// Engine-wide runtime state (the reference's `InfinityContext`).
    pub(crate) context: Context,
    /// cached `SELECT` results keyed by the statement text. A `std::sync::Mutex`
    /// for the same reason as `tables`: every access is one `get` / `len` /
    /// `clear`, never held across an `.await` (see §1.9 of
    /// `docs/THREADS_TO_TOKIO.md`).
    pub(crate) result_cache: Mutex<HashMap<String, Vec<QueryResult>>>,
    /// `ResultCacheManager`: plan-node results the optimizer's
    /// `ResultCacheGetter` reads and the scan fills (`result_cache` config).
    pub(crate) plan_cache: Arc<planner::result_cache::SharedCache>,
    /// the database new unqualified table names are resolved against
    pub(crate) current_db: Mutex<String>,
    /// Per-session database (plan §6.1): `session_id -> db`.
    ///
    /// The reference keeps its sessions in a process-wide map and each one
    /// carries its own `current_db`; two connections that `USE` different
    /// databases must not see each other's choice. `current_db` above stays as
    /// the default a session-less caller (a test, a background task) sees.
    pub(crate) sessions: Mutex<HashMap<i64, String>>,
    /// Ids handed out by `open_session`; never reused, like the reference's.
    /// Per-table write bookkeeping (C++ `TableEntry`), keyed by the
    /// fully-qualified lower-case table name.
    /// Per-table write bookkeeping. A `std::sync::Mutex`, deliberately: every
    /// use is "lock, read or write one entry, unlock" - the longest critical
    /// section is a `HashMap` lookup plus a clone, and **no caller holds it
    /// across an `.await`**. Making it `tokio::sync::Mutex` would force the 102
    /// synchronous accessors of this map (and through them `run_select`,
    /// `run_plan` and the operator chain) to become `async`, for a lock that is
    /// never contended for longer than a hash lookup. See
    /// `docs/THREADS_TO_TOKIO.md` §1.9.
    pub(crate) tables: Arc<Mutex<HashMap<String, TableEntry>>>,
    /// Serialises the schema work a DDL does before its transaction commits.
    ///
    /// `catalog.capture` has a single overlay slot, so two statements staging
    /// a layout rewrite at once would interleave, and the capture has to see a
    /// consistent catalog (a create also races the orphan sweep a snapshot
    /// restore triggers). A DDL whose effects are catalog writes only holds it
    /// for its whole commit; `ALTER … ADD/DROP COLUMN` holds it for the
    /// capture and applies its cells and column files after the conflict
    /// check (`ddl_commit_with_effects`), so those commit phases are ordered by
    /// the transaction manager's conflict matrix instead of this lock.
    pub(crate) ddl_lock: Arc<tokio::sync::Mutex<()>>,
    /// Per-table DDL lock held across `commit_at` for index DDLs (`CreateIndex`,
    /// `DropIndex`) so same-table index mutations serialize without blocking
    /// unrelated tables from coalescing in `sync_wal_to_seq`.
    pub(crate) table_ddl_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Optional background task processor (`BGTaskProcessor`). When attached,
    /// the memindex quota queues a real `DumpMemIndexTask`; otherwise the
    /// quota is enforced synchronously.
    pub(crate) bg_processor: Mutex<Option<Arc<BGTaskProcessor>>>,
    /// Each owned statement holds a read guard through its last effect. A host
    /// takes the write guard to drain those statements and close admission.
    pub(crate) write_admission: Arc<tokio::sync::RwLock<()>>,
    pub(crate) shutdown_requested: tokio::sync::watch::Sender<bool>,
    pub(crate) trigger_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Spann rebuilds queued or running: `(table_id, index name)`.
    ///
    /// A rebuild is minutes on a large segment, and the checkpoint that found
    /// no chain keeps finding none until the task publishes one - without this
    /// set every checkpoint in that window queues the same build again, and two
    /// of them writing the segment's directory would race for the chunk id.
    pub(crate) spann_builds_inflight: Mutex<std::collections::HashSet<(u64, String)>>,
    /// One gate per table, held for a whole write batch.
    ///
    /// The reference's `DumpMemIndex` transaction retries while an append holds
    /// the segment, so it always dumps whole batches; holding the table's gate
    /// for the batch gives the same chunk boundaries deterministically. It is
    /// per table, not one lock for the engine: two appends to different tables
    /// hold different gates and overlap, which is the granularity the
    /// reference's per-block `BlockLock` gives for writes that do not touch the
    /// same block (`storage/block/block_lock`). A dump holds every gate, in key
    /// order, so it sees whole batches.
    pub(crate) batch_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// COPY owns the table's append order from its first reservation through
    /// commit. Ordinary appends share the read side and can still batch WAL syncs.
    pub(crate) import_gates: Mutex<HashMap<String, Arc<tokio::sync::RwLock<()>>>>,
    /// One gate per table: a transaction's bottom half (rows → index entries →
    /// block mirror) runs under its table's gate, so two transactions of the
    /// same table do their bottom work one after the other while transactions
    /// of different tables overlap - the order `BottomExecutor`'s
    /// `crc32(table_id) % n` queues give the reference
    /// (`bottom_executor_impl.cpp:32-78`).
    pub(crate) bottom_gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// One FIFO of bottom-half jobs **per table**, drained on the shared pool.
    ///
    /// The reference routes a transaction to `crc32(table_id) % pool_size`, so
    /// two tables that hash alike wait for each other; with a directory of a
    /// hundred thousand tables that collision is what limits cross-table
    /// parallelism. Here every table has its own queue and one job in flight,
    /// so the in-flight tables are bounded by the pool, not by a hash.
    pub(crate) bottom_queues: Mutex<BottomQueues>,
    /// `Storage::txn_allocator_` (`txn_allocator_impl.cpp:56`): one thread
    /// hands out every append's row ids, so they are contiguous in submission
    /// order. Started lazily; an engine without a stable `Arc` handle (most
    /// tests) allocates inline.
    pub(crate) allocator: Mutex<Option<Arc<Allocator>>>,
    /// How many allocation jobs the `TxnAllocator` thread has run. Lets a test
    /// assert the ids really came from it and not from the fallback.
    pub(crate) allocator_jobs: std::sync::atomic::AtomicUsize,
    /// Write batches since the last `malloc_trim` (see `insert_literals`).
    pub(crate) batches_since_trim: std::sync::atomic::AtomicUsize,
    /// C++'s `SystemInfo::CPUUsage` sleeps 200 ms between two snapshots; an
    /// accessor must not block, so this engine keeps the previous sample and
    /// reports the delta since the last call instead.
    pub(crate) cpu_sample: Mutex<Option<CpuSample>>,
    /// Running queries and the finished-statement history.
    pub(crate) queries: Mutex<diagnostics::QueryRegistry>,
    /// `profile` global variable (C++ `NewCatalog::SetProfile`): while it is
    /// on, a finished statement is appended to the profile history. The
    /// running-query registry is kept either way, as `SHOW QUERIES` needs it.
    pub(crate) profile_enabled: std::sync::atomic::AtomicBool,
    /// Test-only: the next statement **on this engine** panics
    /// (`panic_guard::Engine::arm_injected_panic`). Per engine, not per process:
    /// the server's tests run in parallel and a process-wide flag was consumed by
    /// whichever request ran first, which was usually another test's.
    #[cfg(feature = "testing")]
    pub(crate) armed_panic: std::sync::atomic::AtomicBool,
    /// Test-only: force the next canonical typed-WAL encode to fail, to verify
    /// pre-commit rejection leaves updated rows intact.
    #[cfg(test)]
    pub(crate) force_typed_wal_failure: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) fail_insert_after_publish: std::sync::atomic::AtomicUsize,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        // The chunk-store registry holds the engine's store, and through it the
        // persistence manager - which is the only thing keeping the object
        // catalog open. An engine that leaves its root registered therefore
        // leaks both, and the same object directory cannot be opened again in
        // this process (a reopened engine, or the next test in a suite).
        if self.persistence.is_some() {
            storage::chunk_store::uninstall_chunk_store_for(&self.dir);
        }
    }
}

/// A `cpu_usage` sample: the process's utime+stime ticks and when they were
/// read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CpuSample {
    pub(crate) ticks: u64,
    pub(crate) at: std::time::Instant,
}

/// Linux `USER_HZ`, the unit of the `utime`/`stime` fields of `/proc/self/stat`
/// (`sysconf(_SC_CLK_TCK)`; 100 on every supported Linux target).
pub(crate) const CLOCK_TICKS_PER_SEC: f64 = 100.0;

/// Resident set size in bytes: `VmRSS` from `/proc/self/status`, the exact
/// field C++'s `SystemInfo::MemoryUsage` (`src/metrics/system_info_impl.cpp:305`)
/// parses, with `/proc/self/statm` (field 2 = resident pages) as the fallback
/// for a kernel that does not publish `VmRSS`. Both report the same quantity.
#[cfg(target_os = "linux")]
pub(crate) fn process_rss_bytes() -> u64 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb: u64 = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                return kb * 1024;
            }
        }
    }
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    // 4 KiB is the page size of every Linux target this engine builds for.
    pages * 4096
}

/// The process's resident memory, split where the platform publishes a split.
///
/// The implementation lives in `storage`, next to the other platform probes
/// (`page_size`, `physical_memory_bytes`); this re-export keeps the call sites
/// in the engine reading familiarly.
pub(crate) use storage::process_rss_split;

/// Anonymous (heap) resident bytes on Linux, `None` where the split is not
/// exposed.
///
/// Resident set size in bytes on the platforms without `/proc`: `ps -o rss=`
/// reads the same figure from libproc (macOS) / the BSDs' kernel interface and
/// prints it in KiB. Nothing overflows on the way back to bytes - an RSS is a
/// `u64` many orders of magnitude larger than any process reaches.
#[cfg(not(target_os = "linux"))]
pub(crate) fn process_rss_bytes() -> u64 {
    let pid = std::process::id().to_string();
    let Ok(out) = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
    else {
        return 0;
    };
    let kb: u64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    kb * 1024
}

/// Open file descriptors, the way C++'s `SystemInfo::OpenFileCount`
/// (`src/metrics/system_info_impl.cpp:357`) counts entries in `/proc/<pid>/fd`.
/// macOS and the BSDs mount the same table at `/dev/fd`, so the count is real
/// there too instead of a constant zero.
pub(crate) fn open_file_count() -> u64 {
    let path = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    std::fs::read_dir(path)
        .map(|entries| entries.filter(|e| e.is_ok()).count() as u64)
        .unwrap_or(0)
}

/// The process's CPU time in clock ticks: `/proc/self/stat` fields 14 (utime)
/// and 15 (stime), the first two of the four C++ `cpu_cost_of_process` sums
/// (`utime + stime + cutime + cstime`); the children counters stay out because
/// this process forks nothing.
pub(crate) fn process_cpu_ticks() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The command name is parenthesised and may contain spaces, so the fields
    // after it start at the last ')'. Field 14 of the whole line is field 12
    // after the command name (state=3, ppid=4, …).
    let tail = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// Logical CPUs the kernel reports online (`nproc`), from `/proc/cpuinfo`'s
/// `processor` lines.
pub(crate) fn online_cpu_count() -> u64 {
    let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") else {
        return 1;
    };
    let count = cpuinfo
        .lines()
        .filter(|l| l.starts_with("processor"))
        .count() as u64;
    count.max(1)
}

/// What a pending snapshot restore recreates (the reference's `kRestoreTable`,
/// `kRestoreDatabase` and `kRestoreSystem` transaction types).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreScope {
    Table,
    Database,
    System,
}

/// A snapshot restore that has not been applied yet.
///
/// The reference runs a restore inside a `NewTxn`: nothing is visible until
/// `CommitTxn`, and `Rollback` discards it. [`Engine`] exposes the same
/// two-phase shape: the `begin_restore_*` methods validate that the snapshot
/// exists, the engine is only modified when [`PendingRestore::commit`] runs,
/// and dropping the handle (or calling [`PendingRestore::rollback`]) leaves it
/// untouched.
pub struct PendingRestore<'a> {
    pub(crate) engine: &'a Engine,
    pub(crate) _pin: tokio::sync::OwnedRwLockReadGuard<()>,
    pub(crate) scope: RestoreScope,
    pub(crate) name: String,
}

impl PendingRestore<'_> {
    /// Applies the restore, as `CommitTxn` does for a restore transaction.
    ///
    /// Async, like every other statement-level operation: a restore takes the
    /// DDL turn and writes the catalog and the files, and the statement path
    /// awaits it on a runtime task. A synchronous twin would park the worker
    /// that the DDL turn's holder needs.
    pub async fn commit(self) -> Result<()> {
        match self.scope {
            RestoreScope::Table => self.engine.restore_table_snapshot(&self.name).await,
            RestoreScope::Database => self.engine.restore_database_snapshot(&self.name).await,
            RestoreScope::System => self.engine.restore_system_snapshot(&self.name).await,
        }
    }

    /// Discards the restore, as `NewTxn::Rollback` does.
    pub fn rollback(self) {}
}

/// One append staged by an [`EngineTxn`]: the table, the allocation, the
/// append-log record the reservation created (settled with the commit ts), the
/// encoded rows and the literal rows.
///
/// The **allocation** is kept, not just its base: an append that runs past the
/// segment's last slot is two ranges (`reserve_rows_inline` splits it, because
/// an in-segment offset is a `u32`), and the rows after the seam carry the next
/// segment's id, not `base + k`. The WAL frame names both ranges and the bottom
/// half addresses each row through `seq_at`, so the buffer, the WAL and the
/// index entries agree across the seam.
#[cfg(test)]
pub(crate) struct StagedAppend {
    pub(crate) table: String,
    pub(crate) range: RowRange,
    pub(crate) record: usize,
    pub(crate) encoded: Vec<String>,
    pub(crate) rows: Vec<Vec<Literal>>,
}

#[cfg(test)]
impl StagedAppend {
    /// The row id of the `k`-th row of this append.
    pub(crate) fn seq_at(&self, k: usize) -> usize {
        self.range.seq_at(k)
    }
}

/// The catalog state a staged `DumpMemIndex` transaction validated against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DumpVersion {
    pub(crate) table: catalog::TableMeta,
    pub(crate) index: catalog::IndexMeta,
    /// `Engine::index_epoch` when the dump was staged.
    pub(crate) optimize_epoch: u64,
}

/// A `DumpMemIndex` staged in an [`EngineTxn`] (C++ `NewTxn::DumpMemIndex`).
#[derive(Debug, Clone)]
#[cfg(test)]
pub(crate) struct StagedDump {
    pub(crate) table: String,
    pub(crate) index: String,
    pub(crate) version: DumpVersion,
}

/// A multi-statement transaction (the reference's `NewTxn`).
///
/// Rows and row-id deletes are staged in an [`txn::Txn`] and become
/// visible only at [`EngineTxn::commit`]. A snapshot created through
/// [`EngineTxn::create_table_snapshot`] therefore observes committed state
/// only — an uncommitted append or delete of another live transaction (or of
/// this one) is absent, which is the isolation rule
/// `TableSnapshotTest.test_create_snapshot_{insert,delete}_data` asserts.
///
/// `rollback` discards the staged writes. The row-id allocator is not rewound
/// (the reference frees the append range on rollback; no test here reuses ids
/// from a rolled-back append).
/// A staged `NewTxn`: rows allocated, index dumps queued, nothing visible.
///
/// **Test-only.** The engine's own writes go through the statement path
/// (`insert_literals_inner` and friends), which stages and commits in one
/// chain; nothing outside `#[cfg(test)]` ever holds an `EngineTxn`. It exists
/// because the multi-transaction tests need to interleave two open
/// transactions deliberately - a conflict, a rollback, a snapshot taken while
/// another transaction is uncommitted - and no production caller ever does.
///
/// `dead_code` is allowed rather than gating each accessor: the tests use a
/// different subset per file, so every method is unused from some build's
/// point of view.
#[cfg(test)]
#[allow(dead_code)]
pub struct EngineTxn<'a> {
    pub(crate) engine: &'a Engine,
    /// The same engine, when it lives in an `Arc` (`Engine::open` records a
    /// `Weak` of itself): the bottom half can then be handed to a worker
    /// thread with an owned handle instead of a borrow, as the reference's
    /// `BottomExecutor` does. `None` for an engine built outside an `Arc`, and
    /// the bottom half runs on the caller's thread.
    #[allow(dead_code)] // read once the bottom half is dispatched to a worker
    pub(crate) handle: Option<Arc<Engine>>,
    pub(crate) txn: Option<Txn>,
    /// `(table, first row id, encoded rows, literal rows)` per append.
    pub(crate) appends: Vec<StagedAppend>,
    /// `(table, global row id)` per staged delete.
    pub(crate) deletes: Vec<(String, usize)>,
    /// `DumpMemIndex` requests applied only if their catalog version is still
    /// current at commit.
    pub(crate) dumps: Vec<StagedDump>,
}

/// `NewTxn::CommitBottom` / `NewTxnManager::CommitBottom`: the bottom half of a
/// write commit on its own, so it can run on a worker thread (the reference's
/// `BottomExecutor`) instead of the committing one.
///
/// Rows go in first, index entries after, then the block mirror; the commit is
/// published only once all of it is in place, so a reader never sees rows its
/// index does not know about yet.
/// Publishes a deferred commit when it goes out of scope.
///
/// The bottom half of a commit is what makes the rows, their index entries and
/// the block mirror visible; the reference publishes only after all of it
/// (`SetTxnCommitted`). Holding this guard across that work - rather than
/// calling `finish_bottom` on the success path - keeps the barrier from
/// stalling when the work fails half way.
pub(crate) struct BottomGuard<'a> {
    pub(crate) manager: &'a TxnManager,
    pub(crate) ts: TxnTimeStamp,
}

impl<'a> BottomGuard<'a> {
    pub(crate) fn new(manager: &'a TxnManager, ts: TxnTimeStamp) -> Self {
        Self { manager, ts }
    }
}

impl Drop for BottomGuard<'_> {
    fn drop(&mut self) {
        self.manager.finish_bottom(self.ts);
    }
}

#[cfg(test)]
pub(crate) async fn run_bottom(
    engine: &Engine,
    appends: &[StagedAppend],
    deletes: &[(String, usize)],
    dumps: &[StagedDump],
    txn: Txn,
) -> Result<()> {
    let mut visible: Option<BottomGuard<'_>> = None;
    let mut durability_result: Option<Result<()>> = None;
    if !txn.is_empty() {
        // The bottom half: rows first, index entries after (both are
        // inside `CommitBottom` in the reference). The commit becomes
        // visible only once the index entries are in place, so a reader
        // never sees rows their index does not know about yet.
        let (ts, durability) = engine.txn.commit_deferred(txn).await?;
        durability_result = Some(durability);
        visible = Some(BottomGuard::new(&engine.txn, ts));
        // The block's `version` carries each append's and each delete's
        // commit ts (`BlockVersion::Append` / `Delete`). Each staged append
        // names its own record: another transaction may have appended while
        // this one was committing, and "the last record" would be its.
        for append in appends {
            engine.settle_append_at(&append.table, append.record, ts);
        }
        // The mirror's `version` hides a deleted slot (`BlockVersion::Delete`),
        // so the ids join the table's delete log - the record the SQL path
        // writes - now that the commit is durable. An uncommitted delete leaves
        // it alone, which is what keeps it invisible to a scan and a snapshot.
        let mut delete_ids: std::collections::BTreeMap<&str, Vec<usize>> = Default::default();
        for (table, seq) in deletes {
            delete_ids.entry(table.as_str()).or_default().push(*seq);
        }
        let mut delete_start: std::collections::BTreeMap<&str, (usize, usize)> = Default::default();
        for (table, ids) in &delete_ids {
            let first = engine.note_deleted_ids(table, ids);
            delete_start.insert(table, (first, ids.len()));
        }
        for (table, (first, count)) in &delete_start {
            engine.settle_delete_at(table, *first, *count, ts);
        }
    } else if !dumps.is_empty() {
        // A dump is a write transaction of its own in the reference:
        // `DumpIndexProcessor::DoDump` opens one with
        // `BeginTxnShared(…, kDumpMemIndex)` and commits it, so it spends
        // a commit ts whether or not the index had a tail to seal (the
        // WAL keeps the `DumpIndex` entry). Spending it here is what keeps
        // every later statement's ts where the reference has it.
        let turn = engine.txn.reserve_commit_ts();
        let ts = turn.ts();
        engine.txn.commit_at(txn, ts).await?;
    }
    for append in appends {
        let table = append.table.as_str();
        if engine.any_in_memory_index() || engine.has_index_declaration(table) {
            let schema = engine.table_schema(table).unwrap_or_default();
            let targets = engine.secondary_targets(table, &schema);
            // Tokenising and inserting the full-text terms happens once for the
            // whole append batch (one lock acquisition per column) instead of
            // once per row.
            let mut texts: Vec<(usize, Vec<String>)> = Vec::with_capacity(append.rows.len());
            for (k, row) in append.rows.iter().enumerate() {
                engine.insert_secondary_keys(&targets, append.seq_at(k), row)?;
                texts.push((
                    append.seq_at(k),
                    row.iter().map(|v| v.to_slt_string()).collect(),
                ));
            }
            let batch: Vec<(usize, &[String])> = texts
                .iter()
                .map(|(seq, cells)| (*seq, cells.as_slice()))
                .collect();
            engine
                .update_text_indexes_batch_async(table, &batch, &schema, None)
                .await;
            for (seq, cells) in &texts {
                engine.update_vector_caches(table, *seq, cells).await;
            }
            engine.dump_hnsw_over_capacity(table).await;
            engine
                .dump_sparse_and_multivector_over_capacity(table)
                .await;
            engine.dump_secondary_over_capacity(table).await;
        }
        engine.bump_writes(table);
        engine.note_live_rows(table, append.rows.len() as isize);
    }
    // A delete is a mark in the block version (`DeleteInBlock`): the rows keep
    // their index entries, which a reader drops by the version (or the delete
    // journal before the checkpoint) - the reference never unlinks a posting.
    // Keep the C++ block mirror current at commit, as the reference does
    // (`AppendInBlock`), so a crash never leaves a block the catalog
    // mentions without its files - the reference refuses to open such a
    // directory.
    let touched: std::collections::BTreeSet<&str> = appends
        .iter()
        .map(|append| append.table.as_str())
        .chain(deletes.iter().map(|(table, _)| table.as_str()))
        .collect();
    for table in touched {
        // A column the block format cannot express has no block to hold the
        // row, and the port keeps no row journal either: such a table's rows
        // stay in the append buffer (see `has_block_layout`).
        let defaults = engine.table_defaults(table).unwrap_or_default();
        let stored_types = engine.column_types(table).unwrap_or_default();
        let mut published: Vec<(usize, Vec<Value>)> = Vec::new();
        for append in appends.iter().filter(|append| append.table == table) {
            for (k, text) in append.encoded.iter().enumerate() {
                // Never drop a row because its text form would not parse: the
                // commit has already published it, and the block is the only
                // place its values can come from.
                match engine.parse_stored_row(table, &defaults, &stored_types, text.as_bytes()) {
                    Ok(row) => published.push((append.seq_at(k), row)),
                    Err(_) => published.push((
                        append.seq_at(k),
                        common::row_text::split(text)
                            .into_iter()
                            .map(|c| Value::Str(c.into_owned()))
                            .collect(),
                    )),
                }
            }
        }
        engine.refresh_block_mirror_extra(table, &published)?;
    }
    // The catalog is still current: perform the sealed writes now.
    for dump in dumps {
        engine.dump_index(&dump.table, &dump.index).await?;
    }
    // `NewTxnManager::CommitBottom`: publishing happens when `visible` drops,
    // on the error path too, so the clock never waits on a half-done bottom.
    drop(visible);
    if let Some(durability) = durability_result {
        durability?;
    }
    Ok(())
}

/// The per-table FIFO of bottom-half jobs (`Engine::bottom_queues`).
#[derive(Default)]
pub(crate) struct BottomQueues {
    /// Queued jobs, oldest first, per table key.
    pub(crate) pending:
        std::collections::HashMap<String, std::collections::VecDeque<Arc<BottomWork>>>,
    /// Tables with a job running: at most one of theirs is on the pool.
    pub(crate) running: std::collections::HashSet<String>,
    /// Whether a pool is attached; without one the caller runs the job inline.
    pub(crate) attached: bool,
}

/// The job a table's worker runs for one statement's bottom half.
///
/// It takes **no engine argument**: the body is already bound to the engine it
/// runs on. The pool path closes over an `Arc<Engine>` (the job outlives the
/// statement), the inline path runs its work on a borrow and never builds one
/// of these at all. A `FnOnce(&Engine)` signature could not serve both - the
/// pool job is `'static` and cannot borrow, and a higher-ranked trait object
/// over the borrow does not unify with either closure.
pub(crate) type BottomJob = Box<
    dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> + Send,
>;

/// The post-commit work of one statement, handed to a [`BottomExecutor`]
/// worker (`NewTxnManager::CommitBottom` for a single-table statement).
///
/// The completion handshake is a **tokio oneshot** (plan 6.12.4 step 2): the
/// caller does not need a shared `finished` flag plus a `Condvar`, only "tell me
/// when it is done, and give me the result". The result rides in the message, so
/// the state mutex disappears with the condvar; when the statement path is async
/// the `wait` becomes `await` without another change.
pub(crate) struct BottomWork {
    pub(crate) table_id: String,
    /// The tables' gates, locked on the worker: bottom halves of one table take
    /// their turn in submission (= commit) order.
    pub(crate) gates: Vec<Arc<tokio::sync::Mutex<()>>>,
    pub(crate) work: std::sync::Mutex<Option<BottomJob>>,
    /// The worker's end of the completion channel, taken by `commit_bottom`.
    pub(crate) done: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Result<()>>>>,
    /// The waiter's end, taken by `wait`.
    pub(crate) finished: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Result<()>>>>,
}

impl BottomWork {
    pub(crate) async fn wait(&self) -> Result<()> {
        let receiver = {
            let mut slot = self.finished.lock().unwrap();
            match slot.take() {
                Some(receiver) => receiver,
                // Already answered (or never armed): nothing to wait for.
                None => return Ok(()),
            }
        };
        match receiver.await {
            Ok(result) => result,
            // The sender was dropped without sending: the worker died before
            // the bottom ran. Reporting success would hide a lost commit.
            Err(_) => Err(Error::Txn(
                "a bottom-half task finished without a result".into(),
            )),
        }
    }
}

impl storage::wal::bottom_executor::BottomTask for BottomWork {
    fn table_id(&self) -> &str {
        &self.table_id
    }

    fn is_committing(&self) -> bool {
        true
    }

    fn commit_bottom(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            #[cfg(test)]
            BOTTOM_WORKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let work = self.work.lock().unwrap().take();
            let result = match work {
                Some(work) => {
                    // The gates are awaited, not bridged: this is a task on the
                    // engine's runtime now, so a `block_on` here would park the
                    // very worker that has to poll whatever holds the gate.
                    let mut turns = Vec::with_capacity(self.gates.len());
                    for gate in &self.gates {
                        turns.push(
                            crate::engine::statements::lock_or_report(
                                gate,
                                &format!("drain: bottom gate of {}", self.table_id),
                            )
                            .await,
                        );
                    }
                    work().await
                }
                None => Ok(()),
            };
            // A waiter that has already given up (`wait` was never called, or
            // the receiver dropped) simply loses the message; the bottom itself
            // ran.
            if let Some(sender) = self.done.lock().unwrap().take() {
                let _ = sender.send(result);
            }
        })
    }
}

/// Statements whose bottom half ran on the pool, for tests.
#[cfg(test)]
pub(crate) static BOTTOM_WORKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Statements whose bottom half ran on the pool, for tests.
#[cfg(test)]
pub(crate) fn bottom_work_count() -> usize {
    BOTTOM_WORKS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
impl<'a> EngineTxn<'a> {
    /// C++ `NewTxn::BeginTS`: the read timestamp this transaction sees.
    pub fn begin_ts(&self) -> u64 {
        self.txn.as_ref().map(|t| t.begin_ts).unwrap_or(0)
    }

    /// C++ `NewTxn::Append`: normalize the block like `INSERT` does, reserve
    /// row ids, and stage the encoded rows in the transaction.
    pub async fn append(&mut self, table: &str, rows: Vec<Vec<Literal>>) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let table = self.engine.table_key(table);
        let meta = self
            .engine
            .storage
            .catalog
            .get_table_by_name(&table)?
            .ok_or_else(|| Error::NotFound(format!("table '{table}'")))?;
        let schema = meta.columns.clone();
        let mut rows = align_insert_rows(&schema, &meta.defaults, None, &rows);
        // Integer columns truncate a fractional literal, as the reference's
        // implicit cast does (mirrors `Engine::insert_literals`).
        for row in rows.iter_mut() {
            for (i, cell) in row.iter_mut().enumerate() {
                let int_col = meta
                    .types
                    .get(i)
                    .map(|t| {
                        let t = t.trim().to_ascii_uppercase();
                        t.starts_with("INT")
                            || t.starts_with("TINYINT")
                            || t.starts_with("SMALLINT")
                            || t.starts_with("BIGINT")
                    })
                    .unwrap_or(false);
                if int_col {
                    if let Literal::Float(f) = cell {
                        *cell = Literal::Int(*f as i64);
                    }
                }
            }
        }
        for row in &rows {
            for (i, nn) in meta.not_nulls.iter().enumerate() {
                if *nn && matches!(row.get(i), Some(Literal::Null) | None) {
                    return Err(Error::Invalid(format!(
                        "null value in NOT NULL column '{}'",
                        schema.get(i).cloned().unwrap_or_default()
                    )));
                }
            }
        }
        let range = self.engine.reserve_rows(&table, rows.len(), false).await?;
        let types = self.engine.column_types(&table)?;
        let has_block_layout = self.engine.has_block_layout(&table);
        // Encoded inline, not on the blocking pool. This function has no
        // production caller (it is the test-only `NewTxn::Append` equivalent),
        // so a thread hop would buy nothing; `insert_literals_inner` is the
        // path a real INSERT takes. A batch is bounded by `MAX_APPEND_ROWS`,
        // and `encode_row` is the same work the block writer does anyway.
        let encoded: Vec<String> = rows.iter().map(|row| encode_row(row, &types)).collect();
        let block = typed_append_block(&rows, &types).filter(|_| has_block_layout);
        // `WalCmdAppendV2`: the rows ride in the log's `DataBlock` (the
        // reference's command), and the commit writes them straight into the
        // block - the engine keeps no `row:` key for either. A table no block
        // can hold, or a row the WAL encoder cannot express, contributes no
        // command: its rows reach the disk with the block buffer at the next
        // checkpoint.
        let table_id = meta.id.to_string();
        if let Some(block) = block {
            if let Some(txn) = self.txn.as_mut() {
                txn.set_typed_commands(vec![self.engine.append_command(
                    &table,
                    &table_id,
                    range.ranges(),
                    block,
                )]);
            }
        }
        let n = rows.len();
        if let Some(txn) = self.txn.as_mut() {
            // `NewTxn::Append`: the store type the conflict matrix reads.
            txn.set_op(TxnOp::Append {
                table: table.to_string(),
            });
        }
        let record = range.append;
        self.appends.push(StagedAppend {
            table: table.to_string(),
            range,
            record,
            encoded,
            rows,
        });
        Ok(n)
    }

    /// C++ `NewTxn::Delete` over physical row ids: `(segment_id, offset)` maps
    /// to the engine's global sequence id (`segment << 32 | offset`). Ids that
    /// do not exist in committed state are skipped, as the reference's scan
    /// does.
    pub fn delete_row_ids(&mut self, table: &str, row_ids: &[(u32, u32)]) -> Result<usize> {
        let table = self.engine.table_key(table);
        let mut staged = 0;
        let mut ids: Vec<usize> = Vec::with_capacity(row_ids.len());
        for (segment_id, offset) in row_ids {
            let seq = ((*segment_id as usize) << 32) | (*offset as usize);
            if self.engine.row_is_present(&table, seq) {
                // A deferred tombstone: it rides in the WAL's `DeleteV2` and is
                // applied by the bottom half (`DeleteInBlock`), not as a key -
                // the reference has no `del:` key space.
                self.txn
                    .as_mut()
                    .expect("transaction is open")
                    .delete_deferred(wal_delete_key(&table, seq));
                self.deletes.push((table.clone(), seq));
                ids.push(seq);
                staged += 1;
            }
        }
        Ok(staged)
    }

    /// `NewTxn::CreateTableSnapshot`: reads committed state only, so this
    /// transaction's staged writes are invisible to the snapshot.
    pub async fn create_table_snapshot(&self, db: &str, table: &str, name: &str) -> Result<()> {
        self.engine.create_table_snapshot(db, table, name).await
    }

    /// C++ `NewTxn::DumpMemIndex`: stages the dump of `index` on `table`.
    ///
    /// The dump is applied at [`Self::commit`] only if the table and index
    /// catalogs are unchanged; a `DROP`/`RENAME`/`ALTER` that commits in
    /// between makes the commit fail with a transaction conflict, exactly as
    /// the reference's `CommitTxn` rejects a dump whose meta version moved.
    pub fn dump_index(&mut self, table: &str, index: &str) -> Result<()> {
        let table = self.engine.table_key(table);
        let version = self.engine.dump_version(&table, index)?;
        self.dumps.push(StagedDump {
            table,
            index: index.to_string(),
            version,
        });
        Ok(())
    }

    /// `CommitTxn`: applies the staged batch, then updates the in-memory index
    /// registries and row bookkeeping.
    ///
    /// Async because the bottom half writes chunks and blocks, and those writes
    /// await their own fan-outs.
    pub async fn commit(mut self) -> Result<()> {
        // A transaction is only a staged batch until here, so the mode is
        // checked at commit: a node that turned read-only (or uninitialized)
        // after the append must not publish it (`PhysicalInsert` checks the
        // same condition while executing the request).
        self.engine.ensure_writable()?;
        let Some(txn) = self.txn.take() else {
            return Ok(());
        };
        // Validate every staged dump before touching the engine: a DDL that
        // committed after the dump began (drop db/table/index, rename, alter)
        // bumps the table/index metadata and fails the whole transaction.
        for dump in &self.dumps {
            match self.engine.dump_version(&dump.table, &dump.index) {
                Ok(current) if current == dump.version => {}
                Ok(_) => {
                    return Err(Error::TxnConflict(format!(
                        "index '{}' on '{}' changed before the dump committed",
                        dump.index, dump.table
                    )))
                }
                Err(_) => {
                    return Err(Error::TxnConflict(format!(
                        "index '{}' on '{}' was dropped before the dump committed",
                        dump.index, dump.table
                    )))
                }
            }
        }
        // A table (or its database) dropped after this transaction began makes
        // the staged writes uncommittable, as `CommitTxn` fails when the
        // catalog entry the request targeted is gone (the reference's
        // `test_import_with_index_rollback_cleanup`).
        for table in self
            .appends
            .iter()
            .map(|append| &append.table)
            .chain(self.deletes.iter().map(|(t, _)| t))
        {
            if !self.engine.table_exists(table) {
                return Err(Error::NotFound(format!(
                    "table '{table}' was dropped before commit"
                )));
            }
        }
        // A commit changes visible rows; cached `SELECT` results must not
        // survive it (the SQL path clears the cache for mutating statements).
        self.engine.result_cache.lock().unwrap().clear();
        self.engine.plan_cache.clear();
        let mut delete_counts: std::collections::BTreeMap<String, usize> = Default::default();
        for (table, _) in &self.deletes {
            *delete_counts.entry(table.clone()).or_default() += 1;
        }
        for (table, count) in &delete_counts {
            self.engine.note_live_rows(table, -(*count as isize));
        }
        // Same-table bottom halves take their turn in commit order; different
        // tables do not block each other (`BottomExecutor`'s sharded queues).
        // Acquiring before the timestamp keeps the turn order equal to the
        // commit order the barrier publishes in.
        let mut gate_keys: Vec<String> = self
            .appends
            .iter()
            .map(|append| self.engine.table_key(&append.table))
            .chain(
                self.deletes
                    .iter()
                    .map(|(table, _)| self.engine.table_key(table)),
            )
            .chain(
                self.dumps
                    .iter()
                    .map(|dump| self.engine.table_key(&dump.table)),
            )
            .collect();
        gate_keys.sort();
        gate_keys.dedup();
        let gates: Vec<std::sync::Arc<tokio::sync::Mutex<()>>> = gate_keys
            .iter()
            .map(|table| self.engine.bottom_gate(table))
            .collect();
        let appends = std::mem::take(&mut self.appends);
        let deletes = std::mem::take(&mut self.deletes);
        let dumps = std::mem::take(&mut self.dumps);
        // The reference submits the transaction to the `BottomExecutor` and
        // waits for the worker to call `CommitBottom`; without a pool (or
        // without an owned engine handle for a `'static` job) the bottom half
        // runs here.
        let pool = self
            .handle
            .clone()
            .filter(|_| self.engine.bottom_pool_attached());
        if let Some(engine) = pool {
            let table_id = appends
                .first()
                .map(|append| append.table.clone())
                .or_else(|| deletes.first().map(|(table, _)| table.clone()))
                .or_else(|| dumps.first().map(|dump| dump.table.clone()))
                .unwrap_or_default();
            let (done, finished) = tokio::sync::oneshot::channel();
            let work_engine = std::sync::Arc::clone(&engine);
            let task = std::sync::Arc::new(BottomWork {
                table_id,
                gates,
                work: std::sync::Mutex::new(Some(Box::new(move || {
                    let engine = std::sync::Arc::clone(&work_engine);
                    Box::pin(
                        async move { run_bottom(&engine, &appends, &deletes, &dumps, txn).await },
                    )
                        as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
                }) as BottomJob)),
                done: std::sync::Mutex::new(Some(done)),
                finished: std::sync::Mutex::new(Some(finished)),
            });
            self.engine.submit_bottom(task.clone()).await;
            return task.wait().await;
        }
        let mut turns = Vec::with_capacity(gates.len());
        for (at, gate) in gates.iter().enumerate() {
            let name = gate_keys.get(at).map(String::as_str).unwrap_or("?");
            turns.push(
                crate::engine::statements::lock_or_report(
                    gate,
                    &format!("commit inline: bottom gate of {name}"),
                )
                .await,
            );
        }
        // The dump this reaches takes `flush_lock` with `try_read` only, so it
        // cannot close the commit -> flush_lock / checkpoint -> bottom-gate
        // cycle (`dump_index_transaction` explains why that is unconditional).
        run_bottom(self.engine, &appends, &deletes, &dumps, txn).await
    }

    /// `NewTxn::Rollback`: discards every staged write and counts the rollback
    /// (`NewTxnManager::RollBackTxn` bumps `total_rollbacked_txn_count`, which
    /// `SHOW VARIABLE total_rollback_count` reports).
    pub fn rollback(mut self) {
        if let Some(txn) = self.txn.take() {
            let _ = self.engine.txn.rollback(txn);
        }
        self.appends.clear();
        self.deletes.clear();
        self.dumps.clear();
    }
}

/// `ExplainFragment::Explain` for a plan that is not a `SEARCH`: the root
/// fragment's title, its sink, then the operators and the source the physical
/// plan already lists (`explain_select` and friends), which is the order the
/// reference prints them in (`explain_fragment_impl.cpp:37-67`).
///
/// The fragment type follows `FragmentBuilder`: a table scan is a
/// `ParallelStream`, a plan without one is a `SerialMaterialize`. The sink and
/// source carry the next free node id, as the reference gives them ids of
/// their own while it builds the fragment.
pub(crate) fn fragment_text(lines: Vec<String>) -> Vec<String> {
    // A `SEARCH` plan already comes back rendered per fragment
    // (`explain_search::fragment_lines`).
    if lines
        .first()
        .map(|line| line.starts_with("FRAGMENT"))
        .unwrap_or(false)
    {
        return lines;
    }
    // `FragmentBuilder`: a table scan is a parallel stream, a blocking operator
    // above it turns the fragment into a parallel materialize, and a plan with
    // no scan at all (VALUES, a bare projection) materialises serially.
    let has_scan = lines
        .iter()
        .any(|line| line.to_ascii_uppercase().contains("SCAN"));
    let blocking = lines.iter().any(|line| {
        let line = line.trim_start();
        line.starts_with("-> TOP")
            || line.starts_with("-> AGGREGATE")
            || line.starts_with("-> SORT")
    });
    let fragment_type = match (has_scan, blocking) {
        (false, _) => "SerialMaterialize",
        (true, true) => "ParallelMaterialize",
        (true, false) => "ParallelStream",
    };
    // Node ids in these renderings are the planner's. `FragmentBuilder` takes
    // the sink three ids past the last operator and the source one past the
    // sink (`test/sql/explain` pins the same offsets: ops up to 4, sink 7,
    // source 8).
    let mut last_id = 0u64;
    for line in &lines {
        if let Some(start) = line.find('(') {
            if let Some(end) = line[start..].find(')') {
                if let Ok(id) = line[start + 1..start + end].parse::<u64>() {
                    last_id = last_id.max(id);
                }
            }
        }
    }
    let sink = last_id + 3;
    let source = sink + 1;
    let mut out = Vec::with_capacity(lines.len() + 3);
    out.push(format!("FRAGMENT (1, {fragment_type})"));
    out.push(format!("-> SINK ({sink}) Result"));
    for (i, line) in lines.into_iter().enumerate() {
        // The physical rendering indents its root operator; in a fragment every
        // operator hangs off the sink, so the root gets an arrow too.
        if i == 0 && line.starts_with(' ') && !line.starts_with("->") {
            out.push(format!("->{}", line));
        } else {
            out.push(line);
        }
    }
    out.push(format!("-> SOURCE ({source}) Table"));
    // `ExplainFragment::Explain` appends a blank element after each fragment
    // ("Insert blank elements after each Fragment for alignment",
    // `explain_fragment_impl.cpp:67`); a client sees it as an empty row.
    out.push(String::new());
    out
}

/// Deregisters a statement from the query registry when it returns, and records
/// its duration in the profile history while `profile` is on.
///
/// C++: the `DeferFn` that calls `SessionManager::RemoveQueryRecord` plus
/// `QueryProfiler`'s history enqueue (`query_context_impl.cpp:180-260`).
pub(crate) struct QueryGuard<'a> {
    pub(crate) engine: &'a Engine,
    pub(crate) query_id: u64,
    pub(crate) query_kind: String,
    pub(crate) query_text: String,
    pub(crate) started: std::time::Instant,
}

impl Drop for QueryGuard<'_> {
    fn drop(&mut self) {
        let mut registry = self.engine.queries.lock().unwrap();
        registry.remove_running(self.query_id);
        if self
            .engine
            .profile_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            registry.push_finished(diagnostics::ProfileRow {
                query_id: self.query_id,
                query_kind: self.query_kind.clone(),
                query_text: self.query_text.clone(),
                duration_ns: self.started.elapsed().as_nanos().min(i64::MAX as u128) as i64,
            });
        }
    }
}

pub(crate) fn index_key(table: &str, column: &str) -> String {
    format!("{table}.{column}")
}

/// The identity of one **in-memory index**: the catalog index id, not the
/// column it is built on.
///
/// The reference keys its `MemIndex` map by
/// `idx_seg|{db}|{tbl}|{index_id}|{segment}|mem_index`
/// (`SegmentIndexMeta::GetSegmentIndexTag`), so two indexes on one column are
/// two independent memory objects. Keying the port's registries by column
/// instead made them share one tail: the first dump released it and the second
/// index then found nothing to write (its chunk never appeared), and a second
/// full-text index on a column needed its chunk files copied into its own
/// directory just so the shared reader would find them.
pub(crate) fn mem_index_key(table: &str, index_id: u64) -> String {
    format!("{table}#{index_id}")
}
/// [`index_row`] with the document already tokenised (see
/// [`prepare_doc`]): the write lock is held only for the insertion.
///
/// Inserts one document, spilling a run first when the budget is full.
///
/// The index is locked **inside** this function, one short critical section at
/// a time, rather than held by the caller across the spill's file write: a
/// `std::sync` guard cannot cross an await, and the spill awaits its encode
/// fan-out. The caller passes the shared handle, exactly as
/// `HnswIndexInMem::insert_batch` takes its graph.
pub(crate) async fn index_row_prepared(shared: &SharedTextIndex, doc: &PreparedDoc) {
    // Fast path: it fits, so no lock is given up between the check and the
    // insert.
    {
        let mut index = shared.write().await;
        // Publishing a document makes its row id answerable again, so the id
        // must not stay retired: [`MergeCursor::settle`] filters `overridden` on
        // **every** source, the tail included, so a mark left by the retirement
        // of an older, sealed copy of this row would silence the fresh one - the
        // document counts towards `total_docs` (the cache looks complete) and no
        // `MATCH` returns it. [`TextIndex::complete_seal`] clears the same marks
        // for the rows a new chunk takes; this is the tail's half of that rule.
        index.overridden.remove(&doc.seq);
        let budget = index.budget;
        if index.mem.insert_prepared(doc, budget) {
            return;
        }
    }
    // The write happens with the index **unlocked**: `spill` reads the tail,
    // writes its run file and re-takes the lock to install it.
    let (spilled, budget) = {
        let mut index = shared.write().await;
        let budget = index.budget;
        // A spill run is a transient chunk of the segment its rows belong to
        // (`MemoryIndexer::CommitOffline` writes it beside the chunk files), so
        // it goes into that segment's directory.
        let spill_dir =
            storage::invertedindex::format::segment_chunk_dir(&index.dir, doc.seq >> 32);
        (index.mem.spill(&spill_dir).await, budget)
    };
    let mut index = shared.write().await;
    if spilled && index.mem.insert_prepared(doc, budget) {
        return;
    }
    // Either the run could not be written (no directory, disk error) or this
    // single document is larger than the whole budget. Dropping it would
    // silently lose results, so keep it in memory past the budget; the seal
    // path still writes it.
    index.mem.insert_prepared(doc, usize::MAX);
}

/// Indexes one document's tokens into a `TextIndex` held by value.
///
/// For a caller that owns the index by value (a unit test): the index is not
/// shared yet, so the spill writes its run straight through
/// [`crate::engine::text_index::TextIndex::spill`] on this value instead of
/// going through a shared handle. The budget behaviour is the published one -
/// cross it and the tail spills - which is what the spill tests assert; the
/// published path for a **shared** index is [`index_row_prepared`].
#[cfg(test)]
pub(crate) async fn index_row(index: &mut TextIndex, seq: u64, text: &str) {
    let doc = crate::engine::text_index::prepare_doc(seq, text, &index.tokenizer);
    let budget = index.budget;
    if index.mem.insert_prepared(&doc, budget) {
        return;
    }
    // The run is a transient chunk of the segment its rows belong to
    // (`MemoryIndexer::CommitOffline` writes it beside the chunk files).
    let spill_dir = storage::invertedindex::format::segment_chunk_dir(&index.dir, doc.seq >> 32);
    if index.mem.spill(&spill_dir).await && index.mem.insert_prepared(&doc, budget) {
        return;
    }
    // Either the run could not be written (no directory, disk error) or this
    // single document is larger than the whole budget: keep it in memory past
    // the budget so the seal still writes it.
    index.mem.insert_prepared(&doc, usize::MAX);
}

/// [`index_row_prepared`] for a caller that already holds the index by value
/// and has **not** shared it yet (a `CREATE INDEX` build).
///
/// No spill-await here: a build that has not published yet has no shared
/// handle for the spill to take, and its rows are the first the index holds.
pub(crate) fn index_row_direct(index: &mut TextIndex, doc: &PreparedDoc) {
    let budget = index.budget;
    if !index.mem.insert_prepared(doc, budget) {
        // Past the budget with no way to spill: keep the row, the seal writes it.
        index.mem.insert_prepared(doc, usize::MAX);
    }
}

/// [`index_row_prepared`] for a whole batch: one budget check and at most one
/// spill per document, but the caller already holds the lock once for all of
/// them.
pub(crate) async fn index_rows_prepared(shared: &SharedTextIndex, docs: &[PreparedDoc]) {
    for doc in docs {
        index_row_prepared(shared, doc).await;
    }
}

/// Seals one column's unsealed segment with the write lock **released** for the
/// file write, for a caller that holds the directory's write gate.
///
/// The tail moves into `TextIndex::inflight` while it is written, so the rows
/// stay searchable and a concurrent query never waits for the FST build, the
/// posting encoding or the `fsync` (measured at ~0.9 s for a 20k-row tail, which
/// a lock-held seal put in front of every query on the column). A failed write
/// leaves the tail in flight for the next attempt instead of merging it back
/// into a tail other writers may have appended to.
///
/// A seal is not finished when its files land: the chunk is only reachable once
/// [`SharedTextIndex`]'s owner writes its **catalog record**
/// (`Engine::record_sealed_text_chunks`). A build that loaded the chunk list
/// between the two would not see the chunk, would re-index those rows from the
/// blocks and would write the same `ft_{base_row_id}` name - narrower, if the
/// block boundary falls earlier - so the file and its record have to be
/// published under one gate. Every caller takes it with
/// [`crate::engine::Engine::with_text_dir_gate`], which is also what keeps a
/// seal, a merge, a checkpoint's publish and a rebuild from writing, renaming or
/// unlinking one chunk file at the same time
/// ([`crate::engine::text_index::dir_gate`]).
pub(crate) async fn seal_text_index_gated(shared: &SharedTextIndex) -> Result<()> {
    // Kept as a plain async fn on purpose: its only non-`Send` risk would be a
    // `std::sync` guard, and there is none - every lock here is tokio's.
    let job = {
        let mut index = shared.write().await;
        index.claim_seal()
    };
    let Some(job) = job else {
        return Ok(());
    };
    // No lock held: the segment files are written here.
    let started = std::time::Instant::now();
    let written = job.write(None).await;
    let elapsed_us = started.elapsed().as_micros() as u64;
    let mut index = shared.write().await;
    index.last_seal_us = elapsed_us;
    match written {
        Ok(segment) => index.complete_seal(job, segment),
        Err(error) => {
            index.abort_seal(job);
            common::log_warn!("full-text seal: {error}");
            return Err(Error::Storage(error.to_string()));
        }
    }
    Ok(())
}

/// Runs one column's chunk merge with the index's write lock **released**.
///
/// The plan is made from the chunk headers, the files are rewritten with no
/// index lock at all (a long merge never blocks a query), and the swap back in
/// checks that the chunk list is still the one the plan was made from.
///
/// The three steps run under the **directory's write gate**, so no seal, no
/// rebuild and no other merge can land in between: `apply_merge` unlinks the
/// chunks the plan names, and a list that moved under it would have it delete
/// files another writer had just published under the same name (`dir_gate`).
/// Only the lookups this column shares with a query - the index lock itself -
/// stay outside it.
pub(crate) async fn optimize_text_index_unlocked(
    shared: &SharedTextIndex,
    deleted: &common::RowBitmap,
) -> crate::Result<usize> {
    // Async, so the index lock is taken the same way every other caller takes
    // it. The chunk rewrite and its fsyncs are CPU and I/O, which is what the
    // caller's `spawn_blocking` is for - not the lock.
    let (gate, gate_dir) = {
        let index = shared.read().await;
        (index.gate.clone(), index.dir.clone())
    };
    let _serial = crate::engine::statements::lock_or_report(
        &gate,
        &format!("text dir gate {gate_dir} (optimize merge)"),
    )
    .await;
    let (plan, dir) = {
        let index = shared.read().await;
        let Some(plan) = index.plan_merge(deleted)? else {
            return Ok(0);
        };
        (plan, index.dir.clone())
    };
    // No index lock held: whole chunks are rewritten on the blocking pool, so
    // a long merge never occupies a worker and never blocks a query.
    let merged = {
        let plan_for_merge = plan.clone();
        crate::scheduler::scheduler()
            .spawn_blocking(move || TextIndex::merge_runs(&dir, &plan_for_merge))
            .await
    };
    let mut index = shared.write().await;
    Ok(index.apply_merge(&plan, merged))
}

/// [`optimize_text_index_unlocked`] for a full-text index that is **not** in the
/// engine's cache: maps the chunk list the catalog holds into a detached
/// [`TextIndex`], merges it, and returns what it holds afterwards.
///
/// The reference never consults a memory index here - `OptimizeFtIndex` walks
/// `SegmentIndexMeta`'s chunk ids (`new_txn_index_impl.cpp:2193-2245`) - so an
/// index whose column has not been queried since the process started (or since
/// a compaction dropped its cache entry) is merged like any other. The caller
/// publishes the returned chunk list and drops the detached index, so an
/// optimize tick costs the mapping, not a resident index per column.
///
/// The return value is the merge count and, per surviving chunk,
/// `(segment, base_name, base_row_id, row_count, term_count)`.
pub(crate) async fn merge_text_index_from_catalog(
    dir: &str,
    chunks: &[crate::engine::text_index::CatalogChunk],
    deleted: &common::RowBitmap,
) -> crate::Result<(usize, Vec<crate::engine::text_index::HeldTextChunk>)> {
    let mut index = TextIndex::new(dir.to_string(), TextTokenizer::default());
    // Nothing is re-indexed: `load_sealed_scoped` maps the chunks the catalog
    // names, exactly what the query path's build does before it scans the tail.
    if index.load_sealed_scoped(chunks).await? == 0 {
        return Ok((0, Vec::new()));
    }
    let shared: SharedTextIndex = Arc::new(tokio::sync::RwLock::new(index));
    let done = optimize_text_index_unlocked(&shared, deleted).await?;
    let held = {
        let index = shared.read().await;
        index
            .reader
            .segments
            .iter()
            .map(|segment| {
                let base_row_id = segment.reader.base_row_id();
                (
                    (base_row_id >> 32) as u32,
                    segment.reader.base_name().to_string(),
                    base_row_id,
                    u64::from(segment.docs),
                    segment.total_len,
                )
            })
            .collect()
    };
    Ok((done, held))
}

pub(crate) fn index_delete_row(index: &mut TextIndex, seq: u64) {
    index.mem.delete(seq);
    // A row whose text already went to a sealed segment keeps its old postings
    // there; the fresh text is added to the memory tail, so the sealed copy
    // must be ignored from now on.
    if !index.mem.docs.contains_key(&seq) && index.reader.contains(seq) {
        index.overridden.insert(seq);
    }
}

/// Retires a row id a compaction renumbered: it appears nowhere else any more.
///
/// Unlike [`index_delete_row`], nothing is removed from the memory index: the
/// id was never one of its documents (a merge only moves rows that were already
/// sealed), and `MemoryIndexer::deleted` is walked by `pending_docs` on every
/// query, so adding a retired id there makes each compaction slow the column
/// down for good.
///
/// The id is marked overridden **whatever holds its postings**. The copy of the
/// posting the merge replaced can still sit in the unsealed tail or in a spilled
/// run, and those are read without a tombstone - the id is not a `DELETE`, so
/// `tombstone_set` knows nothing about it. Left in, those postings answer a
/// `MATCH` with rows no fetch can resolve, and a `topn=3` query reports an empty
/// column on a table full of matches.
pub(crate) fn retire_row_ids(index: &mut TextIndex, ids: impl IntoIterator<Item = u64>) {
    index.overridden.extend(ids);
}

pub struct EngineOptions {
    /// When `false`, catalog DDL becomes durable only at a checkpoint
    /// (`Engine::flush`), reproducing `NEW_CONFIG_NOWAL_PATH`.
    pub wal_enabled: bool,
    /// Tokio exchange capacity per pipeline edge.
    pub exchange_capacity: usize,
    /// The reference's object directory (`pm|object|` + one file per object).
    ///
    /// `Some` makes the engine speak that layout: at open it materialises any
    /// `data/` file the records describe but the directory does not hold, and
    /// at every checkpoint it republishes `data/` as one object. `None` keeps
    /// the plain directory the other gates use.
    pub object_dir: Option<std::path::PathBuf>,
    /// C++ `[storage] snapshot_dir`. `None` puts snapshots under the data
    /// root, which is what an engine opened on a temporary directory wants.
    pub snapshot_dir: Option<std::path::PathBuf>,
    /// C++ `[storage] catalog_dir`. `None` puts the catalog at `<dir>/catalog`,
    /// the relative position the reference uses when the setting is left at its
    /// default; an absolute path in the config overrides it.
    pub catalog_dir: Option<std::path::PathBuf>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            wal_enabled: true,
            exchange_capacity: 4,
            object_dir: None,
            snapshot_dir: None,
            catalog_dir: None,
        }
    }
}

pub(crate) type AllocJob = Box<dyn FnOnce(&Engine) + Send>;

/// Depth of the row allocator's queue.
///
/// The same size the background-task queue uses (`DEFAULT_BLOCKING_QUEUE_SIZE`).
/// An append waits for its answer, so the queue only holds jobs the allocator
/// has not picked up yet; the bound exists so a stalled allocator cannot make a
/// burst of appends grow it without limit.
pub(crate) const ALLOC_QUEUE_CAPACITY: usize = 1024;

/// A reserved run of row ids and the append record that describes it.
///
/// The record is what the block's `version` file needs (`BlockVersion::Append`
/// carries the append's commit ts), and it has to be named by index: another
/// statement may append between this one's allocation and its bottom half.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RowRange {
    pub(crate) base: usize,
    pub(crate) append: usize,
    /// The ranges this allocation covers, in order, and how many are valid.
    ///
    /// One range for an append that fits in the segment's remaining slots; two
    /// when it crosses a segment boundary (`TableCache::PrepareAppendNolock`
    /// splits at `DEFAULT_SEGMENT_CAPACITY - row_count_`). A segment's offset is
    /// a `u32` and only `SEGMENT_ROW_CAPACITY` of its values are slots, so
    /// letting one append run past the boundary hands out ids the reference has
    /// no place for.
    ///
    /// An array, not a `Vec`: this travels through a `Mutex` the commit's
    /// `before_wal` callback writes and the bottom half reads by value, and a
    /// heap allocation there would be paid by every insert. Two is enough - a
    /// single append cannot span three segments, because it is at most
    /// `MAX_APPEND_ROWS` and a segment holds `SEGMENT_ROW_CAPACITY`.
    pub(crate) ranges: [(usize, usize); 2],
    pub(crate) range_count: usize,
}

impl RowRange {
    pub(crate) fn single(base: usize) -> Self {
        Self {
            base,
            append: usize::MAX,
            ranges: [(base, 0), (0, 0)],
            range_count: 0,
        }
    }

    /// The rows this allocation covers, in order.
    pub(crate) fn ranges(&self) -> &[(usize, usize)] {
        &self.ranges[..self.range_count]
    }

    /// The id of the `k`-th row of this allocation.
    ///
    /// Not `base + k`: an allocation that crossed a segment boundary has two
    /// ranges and the ids jump at the seam (`segment << 32`).
    pub(crate) fn seq_at(&self, k: usize) -> usize {
        let mut offset = k;
        for (base, count) in self.ranges() {
            if offset < *count {
                return base + offset;
            }
            offset -= count;
        }
        // Past the allocation: fall back to `base + k` so a caller that overruns
        // still names a row instead of silently repeating the last one.
        self.base + k
    }
}

/// `TxnAllocator`: the single thread that hands out row ids.
///
/// The queue is a bounded `tokio` channel, and **both ends are now async**: the
/// consumer is a runtime task that drains with `recv().await`, and the
/// committers - which are all async (`run_bottom`, `insert_literals_inner`,
/// `copy_from_inner`) - send with `send().await`. A job body only touches the
/// in-memory row counter, so nothing on this path needs a blocking thread.
pub(crate) struct Allocator {
    pub(crate) jobs: tokio::sync::mpsc::Sender<AllocJob>,
}

/// Where one `COPY` stands inside the segment it opened.
/// The reference's import claims whole segments up front, so nothing else can
/// allocate inside them; a port that re-read the table's shared `row_counter`
/// per batch would start its next block after another writer's rows.
#[derive(Clone, Debug)]
pub(crate) struct ImportCursor {
    pub(crate) segment: u32,
    pub(crate) offset: u32,
    /// Rows per batch, in stream order. The append records they become are
    /// written **inside the commit** (`PrepareCommitImport` records each block
    /// in the transaction), so a statement that never commits leaves none.
    pub(crate) batches: Vec<usize>,
}

/// The append record a bottom half has to stamp with its commit ts, as the
/// index [`Engine::note_append`] returned (`None` when the transaction staged
/// no append of its own).
///
/// An **index**, not a count: `reserve_rows_at` hands the record back and the
/// callers that append several batches keep one index each. Counting records
/// from the end cannot work - `settle_append_ts` re-sizes the log from that
/// count, and a caller that passes a row count (an `UPDATE` of 10 rows is one
/// record) zeroes every earlier record and loses the create timestamps a
/// previous process wrote.
pub(crate) type AppendRecords = Option<usize>;

/// Renames the projection's output columns with the select-list aliases.
pub(crate) fn apply_select_aliases(plan: &mut LogicalPlan, aliases: &[Option<String>]) {
    match plan {
        LogicalPlan::Projection { names, .. } => {
            for (n, a) in names.iter_mut().zip(aliases.iter()) {
                if let Some(a) = a {
                    *n = a.clone();
                }
            }
        }
        LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Filter { input, .. } => apply_select_aliases(input, aliases),
        _ => {}
    }
}

/// Parses a bare predicate string (`num != 98 AND num != 12`) by wrapping it
/// in a statement; used by the per-search `filter=` option.
pub(crate) fn parse_filter_predicate(text: &str) -> Result<parser::Predicate> {
    let sql = format!("SELECT 1 FROM t WHERE {text};");
    match parser::parse(&sql)?.as_slice() {
        [parser::Statement::Select {
            where_pred: Some(p),
            ..
        }] => {
            // The option string is opaque text parsed here, not by the row
            // resolver, so a subquery would compile to an unknown function and
            // evaluate to NULL (silently dropping matches). Reject it.
            if p.contains_subquery() {
                return Err(Error::Invalid(
                    "subqueries are not supported in a search filter".into(),
                ));
            }
            Ok(p.clone())
        }
        _ => Err(Error::Invalid(format!("invalid filter '{text}'"))),
    }
}

/// The predicate `Filter(Scan)` applies above a scan, if the plan has one.
pub(crate) fn scan_predicate_of(plan: &LogicalPlan) -> Option<Expr> {
    match plan {
        LogicalPlan::Filter { input, predicate } => match &**input {
            LogicalPlan::Scan { .. } => Some(predicate.clone()),
            _ => scan_predicate_of(input),
        },
        LogicalPlan::Projection { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. } => scan_predicate_of(input),
        _ => None,
    }
}

/// Maps a declared column type onto the index-scan `ColumnKind`.
pub(crate) fn column_kind_of(declared: &str) -> planner::index_scan::ColumnKind {
    use planner::index_scan::ColumnKind;
    let ty = declared.to_ascii_lowercase();
    let ty = ty.trim();
    if ty.starts_with("datetime") {
        ColumnKind::DateTime
    } else if ty.starts_with("timestamp") {
        ColumnKind::Timestamp
    } else if ty.starts_with("date") {
        ColumnKind::Date
    } else if ty.starts_with("time") {
        ColumnKind::Time
    } else if ty.starts_with("bool") {
        ColumnKind::Boolean
    } else if ty.starts_with("tinyint") {
        ColumnKind::TinyInt
    } else if ty.starts_with("smallint") {
        ColumnKind::SmallInt
    } else if ty.starts_with("bigint") {
        ColumnKind::BigInt
    } else if ty.starts_with("int") || ty.starts_with("integer") {
        ColumnKind::Integer
    } else if ty.starts_with("double") {
        ColumnKind::Double
    } else if ty.starts_with("float") {
        ColumnKind::Float
    } else if ty.starts_with("json") {
        ColumnKind::Json
    } else {
        // varchar and everything else the secondary index stores as text
        ColumnKind::Varchar
    }
}

/// The secondary-chunk key kind of a declared column type — the reference's
/// `ConvertToOrderedType<T>` (`secondary_index_data.cppm:38-118`): `FLOAT` and
/// `DOUBLE` keep their raw, ordered value (`KeepOrderedSelf`), `INT`/`UINT` are
/// order-mapped and everything else is hashed to a `u64` (`U64` here), which is
/// the reference's `ConvertToHashU64` for `VARCHAR`.
pub(crate) fn secondary_key_kind(declared: &str) -> storage::secondary_segment::KeyKind {
    use storage::secondary_segment::KeyKind;
    let ty = declared.trim().to_ascii_lowercase();
    if ty.starts_with("float") {
        KeyKind::F32
    } else if ty.starts_with("double") {
        KeyKind::F64
    } else if ty.starts_with("datetime") || ty.starts_with("timestamp") {
        // `ConvertToOrderedI64`: `GetEpochTime()`, an ordered `i64`.
        KeyKind::I64
    } else if ty.starts_with("date") || ty.starts_with("time") {
        // `ConvertToOrderedI32`: `DateT`/`TimeT::GetValue()`, an `i32`.
        KeyKind::I32
    } else if ty.starts_with("bigint") {
        // `KeepOrderedSelf<BigIntT>`: the raw `i64`.
        KeyKind::I64
    } else if ty.starts_with("smallint") {
        // `KeepOrderedSelf<SmallIntT>`: `int16_t`, a 2-byte key.
        KeyKind::I16
    } else if ty.starts_with("tinyint") {
        // `KeepOrderedSelf<TinyIntT>`: `int8_t`, a 1-byte key.
        KeyKind::I8
    } else if ty.starts_with("bool") {
        // `KeepOrderedSelf<BooleanT>`: a 1-byte key. Only ever written as a
        // low-cardinality chunk, the reference's own BOOL dispatch.
        KeyKind::Bool
    } else if ty.starts_with("json") {
        // `KeepOrderedString<JsonTermT>`: the column is expanded into one term
        // per path/scalar (`storage::json_index::flatten_json`), and only ever
        // stored as a low-cardinality chunk.
        KeyKind::Bytes
    } else if ty.starts_with("int") {
        // `KeepOrderedSelf<IntegerT>`: the raw `i32`. Storing the value
        // itself (not an order-mapped `u64`) is what makes the chunk
        // byte-identical to the reference's.
        KeyKind::I32
    } else {
        KeyKind::U64
    }
}

/// How a stored cell becomes a chunk's ordered key (`ConvertToOrdered`,
/// `secondary_index_data.cppm:37-72`).
///
/// This is *not* [`secondary_key_kind`]: `INTEGER` and `DATE` share the `i32`
/// chunk width but read the cell differently - the value itself versus the day
/// count - so every place that turns a cell into a key (or a key back into a
/// comparison) has to know which one it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyDomain {
    /// `KeepOrderedSelf` over an integral column: the value is the key.
    Integer,
    /// `KeepOrderedSelf` over `FloatT`/`DoubleT`: the value is the key.
    Float,
    /// `ConvertToOrderedI32`/`I64`: the day count or the epoch time.
    Temporal,
    /// `ConvertToHashU64`: `std::hash` of the varchar/json text.
    Hashed,
}

pub(crate) fn key_domain(declared: &str) -> KeyDomain {
    let ty = declared.trim().to_ascii_lowercase();
    if ty.starts_with("float") || ty.starts_with("double") {
        KeyDomain::Float
    } else if ty.starts_with("date")
        || ty.starts_with("time")
        || ty.starts_with("datetime")
        || ty.starts_with("timestamp")
    {
        KeyDomain::Temporal
    } else if ty.starts_with("int")
        || ty.starts_with("uint")
        || ty.starts_with("tinyint")
        || ty.starts_with("smallint")
        || ty.starts_with("bigint")
    {
        // `INTEGER`, `BIGINT`, `TINYINT`, `SMALLINT` and the port's `UINT`.
        // The narrow spellings have to be listed: `"tinyint"` does not start
        // with `"int"`, and mis-classifying it as `Hashed` made the writer
        // store `std::hash(value)` while `secondary_key_kind` handed the reader
        // an `I8` bound, so every range on such a column came back empty.
        KeyDomain::Integer
    } else {
        KeyDomain::Hashed
    }
}

/// An integer column's chunk key. `INTEGER` and `BIGINT` keep the value itself
/// at the reference's width; anything else (a width the reference's
/// `ConvertToOrdered` does not spell, e.g. `TINYINT`) falls back to the
/// order-mapped `u64`.
pub(crate) fn integer_secondary_key(declared: &str, value: i64) -> Key {
    match secondary_key_kind(declared) {
        KeyKind::I32 => Key::I32(value as i32),
        KeyKind::I64 => Key::I64(value),
        KeyKind::I16 => Key::I16(value as i16),
        KeyKind::I8 => Key::I8(value as i8),
        KeyKind::Bool => Key::Bool(value != 0),
        KeyKind::U64 => Key::U64(ordered_i64_key(value)),
        // A float/double column has no integral key; the caller picked the
        // wrong conversion.
        KeyKind::F32 | KeyKind::F64 => Key::F64(value as f64),
        // A JSON column's key is a term, not an integer.
        KeyKind::Bytes => Key::U64(0),
    }
}

/// A cell's stored text as its column's ordered key — the reference's
/// `ConvertToOrderedKeyValue` for a value that reached the index as text.
///
/// This is what the memory tail stores (`Key::ordered_bytes`), so the tail is
/// ordered like the column: a numeric range is a `BTreeMap::range`, not a walk
/// that parses every key back into a number.
pub(crate) fn text_to_key(declared: &str, text: &str) -> Option<Key> {
    // `BooleanT` is its own ordered key: the low-cardinality writer stores the
    // value as a 0/1 key (`SecondaryIndexDataLowCardinalityImpl<bool>`).
    if declared.trim().to_ascii_lowercase().starts_with("bool") {
        return Some(Key::Bool(matches!(text.trim(), "true" | "1")));
    }
    let key_kind = secondary_key_kind(declared);
    if key_kind == KeyKind::Bytes {
        // A JSON cell has no single ordered key: it becomes several terms, see
        // [`text_to_tail_keys`].
        return None;
    }
    match key_domain(declared) {
        KeyDomain::Integer => Some(integer_secondary_key(
            declared,
            text.trim().parse::<i64>().ok()?,
        )),
        KeyDomain::Float => float_secondary_key(declared, &Value::Float(text.trim().parse().ok()?)),
        KeyDomain::Temporal => Some(match key_kind {
            KeyKind::I32 => Key::I32(temporal_key(declared, text)? as i32),
            _ => Key::I64(temporal_key(declared, text)?),
        }),
        // `ConvertToHashU64`: a varchar (and, until the JSON term encoding is
        // ported, a json document) is keyed by `std::hash` of its text.
        KeyDomain::Hashed => Some(Key::U64(storage::secondary_segment::hash_varchar(text))),
    }
}

/// How a stored cell of one column becomes the **memory tail's keys**.
///
/// Every column contributes one key - the order-preserving encoding of its
/// value - except a JSON document, which the reference expands into one term
/// per path/scalar and writes into a low-cardinality chunk. Those terms are the
/// tail keys here, so a dump can hand them straight to the term array.
///
/// The column's key domain is worked out once: a reopen keys every row the
/// chunks do not hold, and asking it per row cost that walk 5%.
pub(crate) struct TailKeys<'a> {
    declared: &'a str,
    float: bool,
}

impl<'a> TailKeys<'a> {
    pub(crate) fn new(declared: &'a str) -> Self {
        Self {
            declared,
            float: key_domain(declared) == KeyDomain::Float,
        }
    }

    pub(crate) fn of(&self, value: &Value) -> Vec<Vec<u8>> {
        // `SecondaryIndexInMemT::InsertInner` skips a row whose null bit is set
        // (`secondary_index_in_mem_impl.cpp:181-184`): a NULL is not a key, so a
        // predicate that admits it can only come from the row set, never the
        // index.
        if matches!(value, Value::Null) {
            return Vec::new();
        }
        if self.float {
            return float_secondary_key(self.declared, value)
                .map(Key::ordered_bytes)
                .into_iter()
                .collect();
        }
        let text = match value {
            Value::Str(text) => text.clone(),
            other => other.to_slt_string(),
        };
        text_to_tail_keys(self.declared, &text)
    }
}

/// The memory tail's keys of one cell ([`TailKeys`]).
pub(crate) fn value_to_tail_keys(declared: &str, value: &Value) -> Vec<Vec<u8>> {
    TailKeys::new(declared).of(value)
}

/// A `FLOAT`/`DOUBLE` index's key for one value: the value itself at the
/// column's width, `f32` or `f64`, like the reference's `KeepOrderedSelf`
/// (`secondary_index_data.cppm:38`).
///
/// Every writer of such an index - the build, the memory tail, and so every
/// chunk a dump or a merge writes - and every read ([`float_key_range`]) keys a
/// value here. It is never keyed through its text: `to_slt_string` formats a
/// float with six decimals, so a key read back from that text is not the
/// value's own.
pub(crate) fn float_secondary_key(declared: &str, value: &Value) -> Option<Key> {
    let value = float_value(value)?;
    Some(match secondary_key_kind(declared) {
        KeyKind::F32 => Key::F32(value as f32),
        _ => Key::F64(value),
    })
}

/// The number a `FLOAT`/`DOUBLE` index keys `value` from: a cell may reach the
/// index as an integer or as its text as well as a float.
fn float_value(value: &Value) -> Option<f64> {
    match value {
        Value::Float(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        Value::Str(text) => text.trim().parse().ok(),
        Value::Bool(_) | Value::Null | Value::Embedding { .. } => None,
    }
}

/// How far from its value an earlier build could key a `FLOAT`/`DOUBLE` row.
///
/// Those builds keyed the memory tail from the value's six-decimal text, which
/// moves it by up to half a unit in the sixth decimal, and wrote that key into
/// every chunk a dump or a merge made from the tail. Twice that leaves room for
/// the text's own conversion back to a float.
const ROUNDED_KEY_SLACK: f64 = 1e-6;

/// The keys a `FLOAT`/`DOUBLE` index is read between for the inclusive interval
/// `[lo, hi]` (an equality is `[v, v]`).
///
/// Both ends are keyed by [`float_secondary_key`], so a bound on a `FLOAT`
/// column is rounded to `f32` the way its rows were; that rounding keeps
/// order, so no row inside the interval falls outside it. Each end is then
/// moved out by [`ROUNDED_KEY_SLACK`] and one more step at the column's width,
/// so a key an earlier build rounded to six decimals is still read, and so is
/// `-0.0` for `0`. That only adds candidates: every reader checks the rows it
/// fetches against the predicate, and one that cannot does not take a float
/// lookup as the answer ([`Engine::float_secondary_index`]).
///
/// An open end is `Value::Float(±inf)`. `i64::MIN`/`i64::MAX` are literals
/// here like any other integer: a float column can hold them.
pub(crate) fn float_key_range(declared: &str, lo: &Value, hi: &Value) -> Option<(Key, Key)> {
    let end = |value: &Value, upper: bool| -> Option<Key> {
        let value = float_value(value)?;
        let slack = if upper {
            ROUNDED_KEY_SLACK
        } else {
            -ROUNDED_KEY_SLACK
        };
        Some(
            match float_secondary_key(declared, &Value::Float(value + slack))? {
                Key::F32(v) => Key::F32(if upper { v.next_up() } else { v.next_down() }),
                Key::F64(v) => Key::F64(if upper { v.next_up() } else { v.next_down() }),
                other => other,
            },
        )
    };
    Some((end(lo, false)?, end(hi, true)?))
}

/// [`value_to_tail_keys`] for a cell that already reached the index as text.
pub(crate) fn text_to_tail_keys(declared: &str, text: &str) -> Vec<Vec<u8>> {
    if secondary_key_kind(declared) == KeyKind::Bytes {
        return storage::json_index::flatten_json_terms(text)
            .into_iter()
            .map(String::into_bytes)
            .collect();
    }
    text_to_key(declared, text)
        .map(|key| key.ordered_bytes())
        .into_iter()
        .collect()
}

/// One indexed column of a table resolved for a batch of rows: where the value
/// sits in the row, which type fixes its key domain, and — for a functional
/// index — the scalar function to apply before encoding.
pub(crate) struct SecondaryTarget {
    pub(crate) pos: usize,
    pub(crate) declared: String,
    pub(crate) index: std::sync::Arc<SecondaryIndex>,
    pub(crate) func: Option<String>,
}

/// A functional secondary index (`SECONDARYFUNCTIONAL`): the catalog keeps the
/// expression as the index's column, and this record says how to evaluate it.
///
/// The reference stores the bound expression (`function_expression`) and the
/// base column (`column_names`) and evaluates it per column vector
/// (`NewTxn::ExecuteFunctionExpression`, `new_txn_index_impl.cpp:2032`); the
/// port re-evaluates the same scalar function row by row.
#[derive(Debug, Clone)]
pub(crate) struct FunctionalIndex {
    /// The column the function reads.
    pub(crate) base: String,
    /// The scalar function, lower-cased (`lower`, `length`, `abs`, …).
    pub(crate) func: String,
    /// The function's declared return type, which fixes the key domain
    /// (`func_return_type` in the reference's index record).
    pub(crate) returns: String,
}

/// The `(function, base column)` a functional index expression names:
/// `lower(name)` -> `("lower", "name")`.
///
/// `logical_planner_impl.cpp:941-960` accepts exactly one column argument, no
/// nested call and no other argument shape; anything else is rejected when the
/// index is created.
pub(crate) fn functional_parts(expr: &str) -> Option<(String, String)> {
    let expr = expr.trim();
    let open = expr.find('(')?;
    if !expr.ends_with(')') {
        return None;
    }
    let name = expr[..open].trim().to_ascii_lowercase();
    let inner = expr[open + 1..expr.len() - 1].trim();
    if name.is_empty() || inner.is_empty() || inner.contains('(') || inner.contains(',') {
        return None;
    }
    if !inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name, inner.to_ascii_lowercase()))
}

/// `func_return_type` of a functional index: the type the scalar function yields
/// for one column value, spelled as a declared type the key encoder understands.
///
/// The reference binds the expression and takes `FunctionExpression::Type()`
/// (`logical_planner_impl.cpp:976`); the port maps the functions whose result
/// type is fixed by the name (and, for `abs`, by the argument's type).
pub(crate) fn functional_return_type(func: &str, base_type: &str) -> Option<&'static str> {
    match func {
        "lower" | "upper" | "trim" | "ltrim" | "rtrim" | "replace" | "concat" => Some("VARCHAR"),
        "length" | "char_length" | "strpos" | "char_position" | "instr" => Some("BIGINT"),
        "abs" => {
            let base = base_type.trim().to_ascii_uppercase();
            Some(if base.starts_with("FLOAT") || base.starts_with("DOUBLE") {
                "DOUBLE"
            } else {
                "BIGINT"
            })
        }
        "round" | "floor" | "ceil" | "sqrt" | "exp" | "ln" | "log10" | "pow" | "power" => {
            Some("DOUBLE")
        }
        _ => None,
    }
}

/// One row's functional-index value: `func(base)` evaluated on the row.
pub(crate) fn functional_value(func: &str, pos: usize, row: &[Value]) -> Option<Value> {
    let expr = expression::Expr::Func {
        name: func.to_string(),
        args: vec![expression::Expr::Column(pos)],
    };
    let value = expr.eval(row);
    // `InsertInner` skips a NULL cell; a function that yields one has no key.
    (!matches!(value, Value::Null)).then_some(value)
}

/// A computed value as its column's ordered key: the same encoding
/// [`value_to_tail_keys`] applies, without the text round-trip (a computed
/// `DOUBLE` would lose precision on the way through the slt rendering).
pub(crate) fn value_to_key(declared: &str, value: &Value) -> Vec<Vec<u8>> {
    if matches!(value, Value::Null) {
        return Vec::new();
    }
    if key_domain(declared) == KeyDomain::Float {
        return float_secondary_key(declared, value)
            .map(Key::ordered_bytes)
            .into_iter()
            .collect();
    }
    let key = match value {
        Value::Str(text) => return text_to_tail_keys(declared, text),
        Value::Int(i) => integer_secondary_key(declared, *i),
        Value::Float(f) => Key::F64(*f),
        Value::Bool(flag) => Key::Bool(*flag),
        other => return text_to_tail_keys(declared, &other.to_slt_string()),
    };
    vec![key.ordered_bytes()]
}

/// The reference's ordered key for a date/time text (`ConvertToOrderedKeyValue`):
/// `DateT::GetValue()` is the day count since 1970, `TimeT::GetValue()` the
/// second of the day, and `DateTimeT`/`TimestampT::GetEpochTime()` is
/// `days * 86400 + seconds`.
pub(crate) fn temporal_key(declared: &str, text: &str) -> Option<i64> {
    let ty = declared.trim().to_ascii_lowercase();
    let text = text.trim();
    let mut date = ::common::types::DateT::default();
    if ty.starts_with("datetime") || ty.starts_with("timestamp") {
        let (date_text, time_text) = text.split_once(' ')?;
        date.from_string(date_text.trim()).ok()?;
        Some(i64::from(date.value) * 86_400 + i64::from(seconds_since_midnight(time_text)?))
    } else if ty.starts_with("time") {
        Some(i64::from(seconds_since_midnight(text)?))
    } else {
        date.from_string(text).ok()?;
        Some(i64::from(date.value))
    }
}

/// `HH:MM:SS[.ffffff]` -> seconds since midnight, the `TimeT` value.
pub(crate) fn seconds_since_midnight(text: &str) -> Option<i32> {
    let mut parts = text.trim().split(':');
    let hour: i32 = parts.next()?.trim().parse().ok()?;
    let minute: i32 = parts.next()?.trim().parse().ok()?;
    let second: i32 = parts.next()?.trim().split('.').next()?.parse().ok()?;
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) {
        return None;
    }
    Some(hour * 3600 + minute * 60 + second)
}

/// A range bound as a chunk key of `kind`.
pub(crate) fn bound_key(
    kind: storage::secondary_segment::KeyKind,
    declared: &str,
    value: &Value,
) -> Option<storage::secondary_segment::Key> {
    use storage::secondary_segment::{Key, KeyKind};
    match kind {
        KeyKind::U64 => match value {
            Value::Int(i) => Some(Key::U64(ordered_i64_key(*i))),
            _ => None,
        },
        // A float bound moves out toward its own end of the interval, which
        // one bound alone does not know: [`float_key_range`] keys both ends.
        KeyKind::F32 | KeyKind::F64 => None,
        // An integer column's bound is the literal itself.
        KeyKind::I32 if key_domain(declared) == KeyDomain::Integer => match value {
            Value::Int(i) => Some(Key::I32(
                (*i).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            )),
            _ => None,
        },
        KeyKind::I64 if key_domain(declared) == KeyDomain::Integer => match value {
            Value::Int(i) => Some(Key::I64(*i)),
            _ => None,
        },
        // The planner's open ends are `i64::MIN`/`i64::MAX`, and those must
        // clamp to the *i32* limits: `i64::MAX as i32` is -1 and
        // `i64::MIN as i32` is 0, either of which would invert or empty the
        // interval.
        //
        // A strict bound (`d < '1970-01-01'`) is declined by `temporal_key`:
        // the planner rewrites it to `<=` its lexicographic predecessor, which
        // is not a date. The residual filter still answers it, so the rows stay
        // right and only the acceleration is lost.
        KeyKind::I32 => temporal_bound(declared, value)
            .map(|v| Key::I32(v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)),
        KeyKind::I64 => temporal_bound(declared, value).map(Key::I64),
        KeyKind::I8 => match value {
            Value::Int(i) => Some(Key::I8(
                (*i).clamp(i64::from(i8::MIN), i64::from(i8::MAX)) as i8
            )),
            _ => None,
        },
        KeyKind::I16 => match value {
            Value::Int(i) => Some(Key::I16(
                (*i).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16,
            )),
            _ => None,
        },
        // A BOOL column is a low-cardinality chunk; its predicate reaches the
        // index as an equality, but an interval still has to convert.
        KeyKind::Bool => match value {
            Value::Int(i) => Some(Key::Bool(*i != 0)),
            Value::Str(text) => Some(Key::Bool(matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "1"
            ))),
            _ => None,
        },
        // A JSON path range is answered by the low-cardinality term array, not
        // by an ordered-key chunk.
        KeyKind::Bytes => None,
    }
}

/// A date/time bound: the planner passes the literal's text for a finite bound
/// and `Value::Int(i64::MIN/MAX)` for an open end.
pub(crate) fn temporal_bound(declared: &str, value: &Value) -> Option<i64> {
    match value {
        Value::Int(i) => Some(*i),
        Value::Str(text) => temporal_key(declared, text),
        _ => None,
    }
}

/// Order-preserving map of a signed integer into `u64`: `i64::MIN` -> 0.
pub(crate) fn ordered_i64_key(value: i64) -> u64 {
    (value as u64) ^ (1u64 << 63)
}

/// The first base scan a (single-table) plan reads, with its pruned columns.
pub(crate) fn plan_scan_of(plan: &LogicalPlan) -> Option<(String, Vec<String>)> {
    match plan {
        LogicalPlan::Scan { table, columns } | LogicalPlan::IndexScan { table, columns, .. } => {
            Some((table.clone(), columns.clone()))
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Projection { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. } => plan_scan_of(input),
        LogicalPlan::Join { .. }
        | LogicalPlan::Values { .. }
        | LogicalPlan::CrossProduct { .. } => None,
    }
}

/// The index-scan node's candidate, when the plan has one.
pub(crate) fn plan_index_candidate(
    plan: &LogicalPlan,
) -> Option<std::sync::Arc<planner::index_scan::IndexScanCandidate>> {
    match plan {
        LogicalPlan::IndexScan { candidate, .. } => Some(candidate.clone()),
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Projection { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. } => plan_index_candidate(input),
        _ => None,
    }
}

/// Rewrites each row of the unpruned `full` layout into the pruned `columns`
/// layout (C++ `BindingRemapper` for the scan's output).
pub(crate) fn align_rows(
    rows: Vec<Vec<Value>>,
    columns: &[String],
    full: &[String],
) -> Vec<Vec<Value>> {
    if columns.len() == full.len() {
        return rows;
    }
    let Some(first) = rows.first() else {
        return rows;
    };
    if first.len() != full.len() {
        // The caller materialised a different layout (a projected read); leave
        // it alone.
        return rows;
    }
    let positions: Vec<Option<usize>> = columns
        .iter()
        .map(|column| full.iter().position(|name| name == column))
        .collect();
    if positions.iter().any(Option::is_none) {
        return rows;
    }
    rows.into_iter()
        .map(|row| {
            positions
                .iter()
                .map(|i| {
                    row.get(i.expect("checked above"))
                        .cloned()
                        .unwrap_or(Value::Null)
                })
                .collect()
        })
        .collect()
}

/// A secondary index over already-materialised rows: the evaluator supplies the
/// inclusive range, this reports the rows whose key falls inside it.
pub(crate) struct RowSecondaryProvider<'a> {
    pub(crate) rows: &'a [Vec<Value>],
    /// pruned scan position -> position in the materialised row
    pub(crate) positions: &'a [usize],
    /// The candidate's columns, in the evaluator's own order: `column_id` indexes
    /// this list, and the name is what the engine's index registry knows.
    pub(crate) columns: Option<&'a [String]>,
    /// The functional index the predicate was pushed down for, if any: the
    /// registry keys it by its expression (`sqrt(c1)`), while `column_id` only
    /// names the base column, whose values are not what the index stores.
    pub(crate) functional: Option<String>,
    pub(crate) engine: Option<&'a Engine>,
    pub(crate) table: &'a str,
    /// storage sequence id -> position in `rows`. The secondary index is keyed
    /// by the id, so a hit can only select a row the scan holds.
    pub(crate) row_positions: Option<&'a std::collections::HashMap<usize, u32>>,
}

impl planner::index_scan::SecondaryIndexProvider for RowSecondaryProvider<'_> {
    fn range_rows(&self, column_id: usize, start: &Value, end: &Value) -> Vec<u32> {
        // The column's own index answers first: the reference's
        // `IndexFilterEvaluatorSecondary` reads the chunk bitmaps
        // (`index_filter_evaluators_impl.cpp:912`) instead of re-reading rows.
        // A column whose key has no order (a hashed VARCHAR) or that carries no
        // index reports `None`, and the row walk below is the fallback.
        if let (Some(engine), Some(columns), Some(positions)) =
            (self.engine, self.columns, self.row_positions)
        {
            // A functional index is keyed by its expression, which is not the
            // base column `column_id` names.
            let column = self
                .functional
                .clone()
                .or_else(|| columns.get(column_id).cloned());
            if let Some(column) = column {
                if let Some(seqs) =
                    engine.index_range_lookup(self.table, &column, &[(start.clone(), end.clone())])
                {
                    let mut out = Vec::new();
                    for seq in seqs {
                        if let Some(position) = positions.get(&(seq as usize)) {
                            out.push(*position);
                        }
                    }
                    return out;
                }
            }
            // A functional predicate the index could not answer must not fall
            // through to the row walk: it compares the base column's own text
            // against bounds written for the function's output, which silently
            // drops every row whose text differs from its image (`lower`).
            if self.functional.is_some() {
                return (0..self.rows.len() as u32).collect();
            }
        }
        let mut out = Vec::new();
        let position = self.positions.get(column_id).copied().unwrap_or(column_id);
        for (i, row) in self.rows.iter().enumerate() {
            let Some(value) = row.get(position) else {
                continue;
            };
            // The evaluator only narrows the rows the residual predicate then
            // re-checks, so an inconclusive comparison (a NULL or a value the
            // index cannot order) must keep the row rather than drop it.
            let inside = match (value.partial_cmp_value(start), value.partial_cmp_value(end)) {
                (Some(low), Some(high)) => {
                    low != std::cmp::Ordering::Less && high != std::cmp::Ordering::Greater
                }
                _ => true,
            };
            if inside {
                out.push(i as u32);
            }
        }
        out
    }
}

/// A full-text index over already-materialised rows. `postings` answers from
/// the column's inverted index (`ColumnIndexReader::Lookup` in the reference),
/// exactly like `IndexFilterEvaluatorFulltext`, so the filter narrows the
/// candidates instead of waving every row through.
pub(crate) struct RowFulltextProvider<'a> {
    pub(crate) rows: &'a [Vec<Value>],
    /// Expression column id -> position in the materialised row.
    pub(crate) positions: &'a [usize],
    /// The storage sequence id of each row, aligned with `rows`. The inverted
    /// index is keyed by it, so a posting can only select a row the scan
    /// actually materialised (a stale posting must not admit a foreign row).
    pub(crate) row_ids: Option<&'a [usize]>,
    /// Inverted index and tokenizer per `(column, named index)`.
    pub(crate) indexes:
        &'a std::collections::BTreeMap<(usize, Option<String>), (SharedTextIndex, TextTokenizer)>,
    /// Fallback sparse-gram flag when no per-index tokenizer is available.
    pub(crate) substring: bool,
    /// Read guards already held on `indexes`, used by `score` without locking.
    pub(crate) locked:
        Option<&'a std::collections::BTreeMap<(usize, Option<String>), &'a TextIndex>>,
}

impl RowFulltextProvider<'_> {
    fn index_for(
        &self,
        column: usize,
        index: Option<&str>,
    ) -> Option<&(SharedTextIndex, TextTokenizer)> {
        self.indexes.get(&(column, index.map(str::to_owned)))
    }

    /// Whether `column`/`index` matches literal runs contiguously (sparse-gram)
    /// rather than by analyzed token.
    fn is_substring(&self, column: usize, index: Option<&str>) -> bool {
        match self.index_for(column, index) {
            Some((_, tokenizer)) => tokenizer
                .analyzer()
                .is_some_and(|analyzer| analyzer.to_ascii_lowercase().starts_with("sparsegram")),
            None => self.substring,
        }
    }

    fn row_position(&self, column: usize) -> usize {
        self.positions.get(column).copied().unwrap_or(0)
    }

    /// The dictionary terms `term` is looked up as.
    ///
    /// C++ runs the *analyzer* over the `filter_fulltext` text before the query
    /// tree is built (`SearchDriver::ParseSingleWithFields` with
    /// `GetColumn2Analyzer`, `filter_expression_push_down_indexscanfilter_impl.
    /// cpp:980-994`), so the tree holds analyzed terms. Looking the literal up
    /// instead searched the raw word: a `standard` column stores `families` and
    /// its stem `famili`, a query for `family` matched only the document that
    /// spelled it that way, while `MATCH TEXT` (which does analyze) matched
    /// both. The analyzer emits a word *and* its stem at one offset; the query
    /// keeps one term per offset (see [`fold_to_shorter_per_offset`]) and the
    /// caller's boolean tree decides the rest.
    pub(crate) fn query_terms(
        &self,
        column: usize,
        index: Option<&str>,
        term: &str,
    ) -> Vec<String> {
        let needle = term.to_lowercase();
        // A sparse-gram index is a literal-run test over the text, not a term
        // lookup: its analyzer emits grams, which would never match `needle`.
        if self.is_substring(column, index) {
            return vec![needle];
        }
        let Some((_, tokenizer)) = self.index_for(column, index) else {
            return vec![needle];
        };
        // The reference builds the filter's query tree with the same
        // `GetTermListFromAnalyzer` the `MATCH` path uses, so it folds a word
        // and its stem down to one term per offset — the shorter one, the word
        // on a tie. Looking up *every* emitted form (the old behaviour) matched
        // documents the reference does not.
        let mut terms: Vec<String> =
            crate::fold_to_shorter_per_offset(crate::tokenize_index_positions(&needle, tokenizer))
                .into_iter()
                .map(|(term, _)| term)
                .collect();
        terms.sort_unstable();
        terms.dedup();
        if terms.is_empty() {
            terms.push(needle);
        }
        terms
    }

    /// C++ `ColumnIndexReader::Lookup(term, false)`: the row ids whose documents
    /// contain `term`, with stale copies of re-indexed rows removed.
    pub(crate) fn index_postings(
        &self,
        column: usize,
        index_name: Option<&str>,
        term: &str,
    ) -> TermPostings {
        let Some((index, tokenizer)) = self.index_for(column, index_name) else {
            return TermPostings::Unusable;
        };
        if self.row_ids.is_none() {
            return TermPostings::Unusable;
        }
        // A miss here is a writer indexing this column right now. It is not the
        // same thing as "this column cannot answer", and the caller has to tell
        // the two apart (see [`TermPostings`]).
        let Ok(guard) = index.try_read() else {
            return TermPostings::Busy;
        };
        if &guard.tokenizer != tokenizer {
            return TermPostings::Unusable;
        }
        let merged = guard.merge(&[term.to_string()]);
        TermPostings::Hits(
            merged
                .postings
                .get(term)
                .map(|list| list.iter().map(|(doc, _)| *doc as usize).collect())
                .unwrap_or_default(),
        )
    }

    /// [`Self::index_postings`] over every form the analyzer emitted.
    fn analyzed_postings(&self, column: usize, index: Option<&str>, term: &str) -> TermPostings {
        let mut out: std::collections::HashSet<usize> = Default::default();
        for analyzed in self.query_terms(column, index, term) {
            match self.index_postings(column, index, &analyzed) {
                TermPostings::Hits(hits) => out.extend(hits),
                // A property of the column (`Unusable`) or of this moment
                // (`Busy`): one probe is enough, the answer does not change.
                other => return other,
            }
        }
        TermPostings::Hits(out)
    }

    /// Whether `row` matches `term`, decided from the row's own text.
    ///
    /// The fallback for an index a writer is holding (a `try_read` miss, i.e. an
    /// `INSERT` is indexing the same column). Answering "every row" there made
    /// `filter_text` match the whole table while a write was in flight - a filter
    /// that admits everything is not a filter - and there is no residual
    /// predicate to correct it afterwards. The text and the column's analyzer are
    /// both in hand, so the term is matched the way the index would have.
    fn local_hit(
        &self,
        column: usize,
        index: Option<&str>,
        row: &[Value],
        terms: &[String],
        needle: &str,
    ) -> bool {
        let text = match row.get(self.row_position(column)) {
            Some(Value::Str(s)) => s.as_str(),
            Some(other) => return other.to_slt_string().to_lowercase().contains(needle),
            None => return false,
        };
        if self.is_substring(column, index) {
            return text.to_lowercase().contains(needle);
        }
        let Some((_, tokenizer)) = self.index_for(column, index) else {
            // No analyzer to apply: the row text is all there is, and a
            // substring test is the only answer that cannot hide a hit.
            return text.to_lowercase().contains(needle);
        };
        let lowered = text.to_lowercase();
        crate::tokenize_index_positions(&lowered, tokenizer)
            .into_iter()
            .any(|(term, _)| terms.iter().any(|wanted| wanted == &term))
    }
}

/// What the inverted index can say about one term.
pub(crate) enum TermPostings {
    /// The rows whose documents contain it.
    Hits(std::collections::HashSet<usize>),
    /// This column carries no index that answers the filter - no index, no row
    /// ids to map postings onto, or an index built with another analyzer. That
    /// is a property of the plan, not of this moment, so the rows stay and the
    /// residual predicate decides.
    Unusable,
    /// The right index exists but a writer holds its lock: the rows still have
    /// to be filtered, from their own text.
    Busy,
}

impl planner::index_scan::FulltextIndex for RowFulltextProvider<'_> {
    fn postings(&self, column: usize, index: Option<&str>, term: &str) -> Vec<u32> {
        let needle = term.to_lowercase();
        // A sparse-gram index stores grams, not the literal run a regex
        // rewrite asks for. Its dictionary lookup for that run is empty, so
        // answer the literal-run test from the row text instead.
        let substring = self.is_substring(column, index);
        let terms = self.query_terms(column, index, &needle);
        let postings = if substring {
            None
        } else {
            Some(self.analyzed_postings(column, index, &needle))
        };
        let mut out = Vec::new();
        for (i, row) in self.rows.iter().enumerate() {
            let hit = if let Some(postings) = postings.as_ref() {
                match (postings, self.row_ids) {
                    (TermPostings::Hits(postings), Some(ids)) => {
                        ids.get(i).is_some_and(|id| postings.contains(id))
                    }
                    // The index is the right one but a writer holds it: the row's
                    // own text decides. `true` here (the previous fallback) made the
                    // filter admit any row it was handed, which is how
                    // `filter_text` came to match a whole table while an `INSERT`
                    // was running.
                    (TermPostings::Busy, _) => self.local_hit(column, index, row, &terms, &needle),
                    // No usable index for this filter: keep the row and let the
                    // residual predicate decide rather than dropping it.
                    _ => true,
                }
            } else {
                self.local_hit(column, index, row, &terms, &needle)
            };
            if hit {
                out.push(i as u32);
            }
        }
        out
    }

    fn score(&self, column: usize, index: Option<&str>, doc: u32, terms: &[String]) -> f32 {
        if terms.is_empty() {
            return 0.0;
        }
        // `doc` indexes `rows`; inverted postings hold table row ids.
        let Some(doc_id) = self
            .row_ids
            .and_then(|ids| ids.get(doc as usize))
            .map(|id| *id as u64)
        else {
            return 0.0;
        };
        let key = (column, index.map(str::to_owned));
        if let Some(view) = self.locked.and_then(|locked| locked.get(&key)) {
            return bm25_score(view, doc_id, terms);
        }
        let Some((shared, _)) = self.index_for(column, index) else {
            return 0.0;
        };
        match shared.try_read() {
            Ok(guard) => bm25_score(&guard, doc_id, terms),
            // Synchronous path cannot block for a writer; score 0 and let the
            // residual predicate decide.
            Err(_) => 0.0,
        }
    }
}

/// BM25 score of one row over analyzed `terms`, matching the reference
/// `TermDocIterator` (`k1 = 1.2`, `b = 0.75`, `delta = 0`).
pub(crate) fn bm25_score(index: &TextIndex, doc_id: u64, terms: &[String]) -> f32 {
    let n_docs = index.total_docs().max(1) as f32;
    let avgdl = ((index.corpus_len() as f64 / n_docs as f64) as f32).max(1e-9);
    let dl = index.doc_len_opt(doc_id).unwrap_or(0) as f32;
    let ranker = crate::wand::Bm25Ranker::new(0.0);
    let mut total = 0.0f32;
    for term in terms {
        let mut stream = index.term_stream(term);
        let df = stream.df() as f32;
        if df <= 0.0 {
            continue;
        }
        stream.advance(doc_id);
        if stream.doc() != Some(doc_id) {
            continue;
        }
        let tf = stream.tf() as f32;
        if tf <= 0.0 {
            continue;
        }
        let idf = ranker.idf(n_docs, df);
        total += ranker.score_with(tf, dl, avgdl, idf, 1.0, 0.0);
    }
    total
}

/// The options text of the first `filter_fulltext` expression in `expr`.
pub(crate) fn fulltext_options(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::FullText(_, _, options) => Some(options.as_str()),
        Expr::And(a, b) | Expr::Or(a, b) => fulltext_options(a).or_else(|| fulltext_options(b)),
        Expr::Not(a) => fulltext_options(a),
        _ => None,
    }
}

/// The column a `filter_fulltext` expression reads, if `expr` contains one.
pub(crate) fn fulltext_column(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::FullText(i, _, _) => Some(*i),
        Expr::And(a, b) | Expr::Or(a, b) => fulltext_column(a).or_else(|| fulltext_column(b)),
        Expr::Not(a) => fulltext_column(a),
        _ => None,
    }
}

/// Every `(column, named index)` pair read by a `filter_fulltext` in `expr`, sorted.
pub(crate) fn fulltext_columns_with_index(expr: &Expr) -> Vec<(usize, Option<String>)> {
    fn collect(expr: &Expr, out: &mut std::collections::BTreeSet<(usize, Option<String>)>) {
        match expr {
            Expr::FullText(i, _, options) => {
                out.insert((
                    *i,
                    planner::fulltext_index_option(options).map(str::to_owned),
                ));
            }
            Expr::And(a, b) | Expr::Or(a, b) => {
                collect(a, out);
                collect(b, out);
            }
            Expr::Not(a) => collect(a, out),
            _ => {}
        }
    }
    let mut out = std::collections::BTreeSet::new();
    collect(expr, &mut out);
    out.into_iter().collect()
}

/// Applies the index-scan candidate to the fetched rows (C++ `LogicalIndexScan`
/// yields exactly the rows its evaluator selects).
#[allow(clippy::too_many_arguments)] // one argument per planner hint the filter reads
pub(crate) fn apply_index_filter(
    rows: Vec<Vec<Value>>,
    row_ids: Option<&[usize]>,
    fulltext_indexes: &std::collections::BTreeMap<
        (usize, Option<String>),
        (SharedTextIndex, TextTokenizer),
    >,
    locked_fulltext: Option<&std::collections::BTreeMap<(usize, Option<String>), &TextIndex>>,
    candidate: &planner::index_scan::IndexScanCandidate,
    positions: &[usize],
    fulltext_substring: bool,
    engine: Option<&Engine>,
    table: &str,
    index_columns: Option<&[String]>,
) -> Result<Vec<Vec<Value>>> {
    if rows.is_empty() {
        return Ok(rows);
    }
    let row_count = rows.len() as u32;
    let row_positions: Option<std::collections::HashMap<usize, u32>> = row_ids.map(|ids| {
        ids.iter()
            .enumerate()
            .map(|(i, id)| (*id, i as u32))
            .collect()
    });
    // The evaluator's own expression decides which registered index answers a
    // functional predicate; `column_id` only names its base column.
    let functional = match (&candidate.evaluator, engine, index_columns) {
        (
            planner::index_scan::IndexFilterEvaluator::Secondary(secondary),
            Some(engine),
            Some(columns),
        ) => engine.functional_expression_for(table, &secondary.src_expr, columns),
        _ => None,
    };
    let secondary = RowSecondaryProvider {
        rows: &rows,
        positions,
        columns: index_columns,
        functional,
        engine,
        table,
        row_positions: row_positions.as_ref(),
    };
    let mut ctx = planner::index_scan::IndexEvalContext::new(row_count).with_secondary(&secondary);
    let fulltext = RowFulltextProvider {
        rows: &rows,
        positions,
        row_ids,
        indexes: fulltext_indexes,
        substring: fulltext_substring,
        locked: locked_fulltext,
    };
    ctx = ctx.with_fulltext(&fulltext);
    let mask = candidate.evaluator.evaluate(&ctx)?;
    // The evaluator decides which rows the index scan yields (C++
    // `PhysicalIndexScan`): an all-false mask means the scan produces nothing,
    // even when the residual predicate would have accepted the row. Keeping
    // every row here turned the filter into a no-op.
    if mask.count_true() == 0 {
        return Ok(Vec::new());
    }
    Ok(rows
        .into_iter()
        .enumerate()
        .filter(|(i, _)| mask.is_true(*i as u32))
        .map(|(_, row)| row)
        .collect())
}

pub(crate) fn nested_loop_join(
    left: &[Vec<Value>],
    right: &[Vec<Value>],
    left_key: usize,
    right_key: usize,
    left_width: usize,
) -> Vec<Vec<Value>> {
    let mut out = Vec::new();
    for l in left {
        let lk = l.get(left_key);
        for r in right {
            if let (Some(a), Some(b)) = (lk, r.get(right_key)) {
                if a == b {
                    let mut row = l.clone();
                    row.extend(r.iter().cloned());
                    out.push(row);
                }
            }
        }
    }
    let _ = left_width;
    out
}

/// Resolves a data file path, mapping Infinity's fixture prefix
/// `/var/infinity/test_data/…` onto `INFINITY_DATA_DIR` (searched recursively).
pub(crate) fn resolve_data_path(path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.exists() {
        return p;
    }
    if let Ok(base) = std::env::var("INFINITY_DATA_DIR") {
        let base = PathBuf::from(base);
        if let Some(name) = p.file_name() {
            if let Some(found) = find_file(&base, name) {
                return found;
            }
        }
        let joined = base.join(path.trim_start_matches('/'));
        if joined.exists() {
            return joined;
        }
    }
    p
}

pub(crate) fn find_file(dir: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let path = e.path();
        if path.is_dir() {
            if let Some(f) = find_file(&path, name) {
                return Some(f);
            }
        } else if path.file_name() == Some(name) {
            return Some(path);
        }
    }
    None
}

/// Splits one CSV line, honouring double-quoted fields (with `""` escapes).
pub(crate) fn csv_fields(line: &str, delim: char) -> Vec<String> {
    // Fast path: no quote anywhere means every field is a plain slice of the
    // line, so nothing has to be re-encoded character by character. A
    // `COPY` of a numeric/text file hits this for all 8.4 M rows.
    if !line.as_bytes().contains(&b'"') {
        // Exactly what the character loop below produces for this input: the
        // field text is copied verbatim (the loop only trims around a quote).
        return line.split(delim).map(|f| f.to_string()).collect();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if in_q => {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_q = false;
                }
            }
            '"' => {
                // A quote only opens a field when it is the first character
                // (RFC 4180); elsewhere it is literal (e.g. prose in a
                // tab-delimited body column).
                if cur.is_empty() {
                    in_q = true;
                } else {
                    cur.push('"');
                }
            }
            c if c == delim && !in_q => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// Normalises a CSV cell on the import path.
///
/// A `VARCHAR` cell is the file's bytes, unmodified: the reference hands the raw
/// `std::string_view` to `ColumnVector::AppendVarcharInner`, so leading and
/// trailing spaces survive and a bracketed value is never re-joined. Rewriting
/// every cell that merely *looked* like a vector corrupted real prose
/// (`[[GeForce FX]]` became `[[GeForce,FX]]`, 2,719 lines of enwiki) and
/// stripped the edge spaces of another 93,780; the caller therefore passes
/// `trim = false` for a text column.
///
/// Every other type is *parsed* by the reference (`StringToValue`), so the port
/// keeps trimming those cells before parsing. A vector column's compact
/// `[1,2]` rendering is not produced here either - `encode_cell_stored` owns it,
/// which is where the reference's `AppendEmbedding` equivalent lives.
///
/// The fast path is unchanged: a cell that needs no trim is borrowed straight
/// out of the line, so a plain numeric/text `COPY` still allocates no `String`
/// per field (16.7 M allocations on 8.4 M two-column rows).
#[cfg(test)]
pub(crate) fn normalize_cell_cow(s: &str, trim: bool) -> std::borrow::Cow<'_, str> {
    if !trim {
        return std::borrow::Cow::Borrowed(s);
    }
    let t = s.trim();
    if t.len() == s.len() {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(t.to_string())
    }
}

/// Normalises a CSV cell on the import path with vector/array bracket
/// normalisation for non-text, non-JSON columns (e.g. `"[2 3 4]"` → `"[2,3,4]"`).
pub(crate) fn normalize_csv_cell_cow(
    s: &str,
    trim: bool,
    normalize_vector: bool,
) -> std::borrow::Cow<'_, str> {
    if !trim {
        return std::borrow::Cow::Borrowed(s);
    }
    let t = s.trim();
    if normalize_vector && t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        let mut out = String::from("[");
        let mut first = true;
        for token in t[1..t.len() - 1]
            .split([',', ' ', '\t'])
            .filter(|x| !x.is_empty())
        {
            if !first {
                out.push(',');
            }
            first = false;
            let lead = token.len() - token.trim_start_matches('[').len();
            let trail = token.len() - token.trim_end_matches(']').len();
            let core = &token[lead..token.len() - trail];
            for _ in 0..lead {
                out.push('[');
            }
            match core.parse::<f64>() {
                Ok(f) => out.push_str(&fmt_num(f)),
                Err(_) => out.push_str(core),
            }
            for _ in 0..trail {
                out.push(']');
            }
        }
        out.push(']');
        return std::borrow::Cow::Owned(out);
    }
    if t.len() == s.len() {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(t.to_string())
    }
}

/// Decodes a COPY `DELIMITER` option (`\t`, `\n`, … or a literal char).
///
/// Mirrors zsv's `zsv_scanner_init`: a NUL delimiter (what an unset SDK
/// option turns into) and the illegal `\n`/`\r`/`"` all fall back to `,`.
pub(crate) fn decode_delimiter(v: &str) -> char {
    match v {
        "\\t" => '\t',
        _ => match v.chars().next() {
            Some(c) if c != '\0' && c != '\n' && c != '\r' && c != '"' => c,
            _ => ',',
        },
    }
}

/// Shared with `expression`'s lazy embedding rendering so the two crates cannot
/// drift on C++-compatible float formatting.
pub(crate) use common::{fmt_f32_cpp, fmt_f64_cpp};

pub(crate) fn fmt_num(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

/// A positional integer argument (`SEARCH MATCH TEXT (col, query, <topn>, …)`).
/// Only an integer literal counts: a string like `'10'` there is an option.
pub(crate) fn arg_usize(e: &ExprAst) -> Option<usize> {
    match e {
        ExprAst::Literal(Literal::Int(n)) => usize::try_from(*n).ok(),
        _ => None,
    }
}

pub(crate) fn arg_str(e: Option<&ExprAst>) -> Option<String> {
    match e? {
        ExprAst::Literal(Literal::Str(s)) => Some(s.clone()),
        ExprAst::Column(c) => Some(c.clone()),
        _ => None,
    }
}

/// The bare column names of a `MATCH` target: a comma-separated list whose
/// entries may carry a `^boost` suffix (e.g. `doctitle,body^5`).
pub(crate) fn match_columns(target: &str) -> Vec<String> {
    target
        .split(',')
        // `col@index^5` names the column, the index to search it with, and an
        // optional boost.
        .map(|c| {
            let c = c.split('^').next().unwrap_or(c);
            c.split('@').next().unwrap_or(c).trim().to_string()
        })
        .filter(|c| !c.is_empty())
        .collect()
}

pub(crate) fn arg_int(e: &ExprAst) -> Option<i64> {
    match e {
        ExprAst::Literal(Literal::Int(i)) => Some(*i),
        ExprAst::Literal(Literal::Float(f)) => Some(*f as i64),
        _ => None,
    }
}

pub(crate) fn parse_vec_str(s: &str) -> Vec<f64> {
    let t = s.trim().trim_start_matches('[').trim_end_matches(']');
    t.split([',', ' '])
        .filter(|x| !x.is_empty())
        .filter_map(|x| x.parse::<f64>().ok())
        .collect()
}

/// [`parse_vec_str`] straight into `f32`: the HNSW build and its append hook
/// feed an `f32` graph, and going through `f64` parsed into one vector only to
/// copy every element into another doubled the work on a 10k-row build.
pub(crate) fn parse_vec_f32(s: &str) -> Vec<f32> {
    let t = s.trim().trim_start_matches('[').trim_end_matches(']');
    t.split([',', ' '])
        .filter(|x| !x.is_empty())
        .filter_map(|x| x.parse::<f32>().ok())
        .collect()
}

/// Splits a stored multi-vector value into `dims`-sized token rows. Bit
/// columns are scored as hamming and are not part of the MaxSim index.
pub(crate) fn parse_multivector_doc(text: &str, dims: usize) -> Option<Vec<Vec<f32>>> {
    let flat: Vec<f32> = text
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split([',', '[', ']'])
        .filter_map(|x| x.trim().parse::<f32>().ok())
        .collect();
    if dims == 0 || flat.is_empty() || !flat.len().is_multiple_of(dims) {
        return None;
    }
    Some(flat.chunks_exact(dims).map(|c| c.to_vec()).collect())
}

pub(crate) fn parse_multivector_query_doc(
    text: &str,
    dims: usize,
) -> Result<Option<Vec<Vec<f32>>>> {
    if materialization::active() && dims != 0 {
        let values = text.split([',', '[', ']']).count();
        materialization::reserve_elements::<f32>(values.saturating_mul(2))?;
        materialization::reserve_elements::<Vec<f32>>(values.div_ceil(dims))?;
    }
    Ok(parse_multivector_doc(text, dims))
}

pub(crate) fn query_multivector_rows(
    items: &[String],
    dims: usize,
) -> Result<Option<Vec<Vec<f32>>>> {
    if dims == 0 {
        return Ok(None);
    }
    if materialization::active() {
        let values = items
            .iter()
            .map(|part| part.split([',', '[', ']', ' ', '\t', '\n']).count())
            .sum::<usize>();
        materialization::reserve_elements::<(f64, Vec<f64>, f32)>(values)?;
        materialization::reserve_elements::<f32>(values)?;
        materialization::reserve_elements::<Vec<f32>>(values.div_ceil(dims))?;
    }
    let flat = query_floats(items);
    if flat.is_empty() || !flat.len().is_multiple_of(dims) {
        return Ok(None);
    }
    Ok(Some(flat.chunks_exact(dims).map(<[f32]>::to_vec).collect()))
}

/// Parses sparse items like `"0:1.0"` into `(index, value)` pairs.
pub(crate) fn parse_sparse(items: &[String]) -> Vec<(usize, f64)> {
    items
        .iter()
        .filter_map(|it| {
            let (i, v) = it.split_once(':')?;
            Some((
                i.trim().parse::<usize>().ok()?,
                v.trim().parse::<f64>().ok()?,
            ))
        })
        .collect()
}

pub(crate) fn parse_sparse_str(s: &str) -> Vec<(usize, f64)> {
    let t = s.trim().trim_start_matches('[').trim_end_matches(']');
    if t.trim().is_empty() {
        return Vec::new();
    }
    t.split(',')
        .filter_map(|it| {
            let (i, v) = it.split_once(':')?;
            Some((
                i.trim().parse::<usize>().ok()?,
                v.trim().parse::<f64>().ok()?,
            ))
        })
        .collect()
}

/// Recursively extracts the leaf vectors of a (nested) tensor literal.
///
/// One pass over the bytes rather than a `split_top_level` per level: a
/// `tensorarray,100,float` cell is `100` tensors of `100 x 100` numbers, so the
/// recursive form allocated a `Vec<&str>` per group - a million of them - and
/// that was 96% of a five-row tensor scan.
pub(crate) fn parse_tensor_leaves(text: &str) -> Vec<Vec<f64>> {
    let bytes = text.as_bytes();
    let mut out: Vec<Vec<f64>> = Vec::new();
    let mut current: Vec<f64> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                i += 1;
            }
            b']' => {
                // A leaf is one innermost `[…]` group: its numbers end here.
                // The outer closers find `current` already empty, so they are
                // no-ops - which is what keeps the grouping of a
                // `[[[…]]]` cell intact without a `split_top_level` per level.
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                i += 1;
            }
            b',' | b' ' | b'\t' | b'\n' => {
                i += 1;
            }
            _ => {
                // A number runs to the next bracket or separator; it belongs to
                // the innermost group that is still open.
                let start = i;
                while i < bytes.len()
                    && !matches!(bytes[i], b'[' | b']' | b',' | b' ' | b'\t' | b'\n')
                {
                    i += 1;
                }
                if let Ok(v) = text[start..i].parse::<f64>() {
                    current.push(v);
                }
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// A float literal always carrying a fractional part, so the SQL lexer reads it
/// as a float rather than an integer.
pub fn fmt_float_literal(f: f64) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(16);
    let _ = write!(&mut s, "{f}");
    if !(s.contains('.') || s.contains('e') || s.contains("inf") || s.contains("NaN")) {
        s.push_str(".0");
    }
    s
}

/// The query vectors of a `SEARCH MATCH …` statement, flattened row-major.
///
/// The parser hands a nested literal over as **one string per outer group** -
/// `[[1.0,0.0,0.0]]` arrives as `["[1.0,0.0,0.0]"]`, not as three numbers - so
/// parsing each item as a single `f32` yields nothing. That is exactly how the
/// multi-vector path came to be skipped on every query: the index was built,
/// mirrored and never read, and the exhaustive scan answered instead (a second
/// per query at 2e5 documents against a few milliseconds from the index).
pub(crate) fn query_floats(items: &[String]) -> Vec<f32> {
    let mut out: Vec<f32> = Vec::with_capacity(items.len());
    for item in items {
        let leaves = parse_tensor_leaves(item);
        if leaves.is_empty() {
            // A flat list reaches here as bare numbers, one item each.
            if let Ok(v) = item.trim().parse::<f32>() {
                out.push(v);
            }
        } else {
            out.extend(leaves.iter().flatten().map(|v| *v as f32));
        }
    }
    out
}

/// Parses a stored bit tensor (`[[01110111],[11011011]]`) into per-embedding
/// `0.0`/`1.0` vectors, one per bracketed bit string.
pub(crate) fn parse_bit_leaves(text: &str) -> Vec<Vec<f64>> {
    let t = text.trim();
    let inner = t
        .strip_prefix('[')
        .unwrap_or(t)
        .strip_suffix(']')
        .unwrap_or(t);
    if inner.trim().is_empty() {
        return Vec::new();
    }
    if inner.trim_start().starts_with('[') {
        let mut out = Vec::new();
        for g in split_top_level(inner) {
            out.extend(parse_bit_leaves(&g));
        }
        out
    } else {
        let v: Vec<f64> = inner
            .chars()
            .filter(|c| *c == '0' || *c == '1')
            .map(|c| if c == '1' { 1.0 } else { 0.0 })
            .collect();
        if v.is_empty() {
            Vec::new()
        } else {
            vec![v]
        }
    }
}

/// Splits `a,[b,c],d` on top-level commas (ignoring commas inside brackets).
pub(crate) fn split_top_level(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '[' => {
                depth += 1;
                cur.push(c);
            }
            ']' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// MaxSim: sum over query vectors of the best (max) dot against the doc vectors
/// of one tensor. Both operands are rounded to their declared element type and
/// accumulated in `f32`, mirroring the C++ engine's aligned-`f32` arithmetic.
/// For a `bit` column the query dot is an inner product over the set bits.
pub(crate) fn tensor_maxsim(q: &[Vec<f64>], d: &[Vec<f64>], col: ElemType, qry: ElemType) -> f64 {
    // Everything but a bit column is scored in `f32`, and the doc side is
    // reused by every query vector, so it is narrowed once here instead of
    // inside each of the `q.len() * d.len()` dot products. A
    // `tensorarray,100,float` scan runs 10 000 of those per tensor.
    if col != ElemType::Bit {
        let narrowed: Vec<Vec<f32>> = d
            .iter()
            .map(|dv| dv.iter().map(|v| quantize_elem(*v, col)).collect())
            .collect();
        let query: Vec<Vec<f32>> = q
            .iter()
            .map(|qv| qv.iter().map(|v| quantize_elem(*v, qry)).collect())
            .collect();
        return maxsim_f32(&query, &narrowed);
    }
    let mut sum = 0f32;
    for qv in q {
        let width = qv.len();
        if width == 0 {
            continue;
        }
        let mut best = f32::NEG_INFINITY;
        for dv in d {
            // A stored tensor row may concatenate several `dim`-sized vectors
            // (the C++ writer emits one flat list); compare each slice. This is
            // `dv.len() == width` or a whole multiple of it.
            if dv.len() < width || dv.len() % width != 0 {
                continue;
            }
            // `chunks` rather than a collected `Vec`: this loop runs once per
            // (query vector, doc vector) pair, and the allocation was a visible
            // part of a tensor match.
            for piece in dv.chunks(width) {
                let score = if col == ElemType::Bit {
                    if qry == ElemType::Bit {
                        // Hamming distance: higher score means more different.
                        let diff = qv
                            .iter()
                            .zip(piece)
                            .filter(|(a, b)| (**a != 0.0) != (**b != 0.0))
                            .count();
                        -(diff as f32)
                    } else {
                        let mut acc = 0f32;
                        for (a, b) in qv.iter().zip(piece) {
                            if *b != 0.0 {
                                acc += quantize_elem(*a, qry);
                            }
                        }
                        acc
                    }
                } else {
                    // Unreachable: a non-bit column took the `f32` path above.
                    // Kept as a defensive zero rather than a panic so a future
                    // element type cannot take the process down mid-scan.
                    0.0
                };
                if score > best {
                    best = score;
                }
            }
        }
        if best.is_finite() {
            sum += best;
        }
    }
    sum as f64
}

/// MaxSim over two already-narrowed operands.
///
/// Split from [`tensor_maxsim`] so the narrowing happens once per tensor: the
/// doc side is compared against every query vector, and a
/// `tensorarray,100,float` scan narrows 10 000 vectors per tensor otherwise.
fn maxsim_f32(q: &[Vec<f32>], d: &[Vec<f32>]) -> f64 {
    use std::simd::{f32x8, num::SimdFloat};

    // Flattened: a `Vec<Vec<f32>>` costs one pointer hop per row, and this runs
    // 10 000 dot products per tensor. The rows are all `width` wide for the
    // shapes this scores, so a flat buffer with `width`-sized windows is the
    // same data without the indirection.
    let width = q.first().map(|v| v.len()).unwrap_or(0);
    if width == 0 {
        return 0.0;
    }
    let q_flat: Vec<f32> = q.iter().flat_map(|v| v.iter().copied()).collect();
    let d_flat: Vec<f32> = d.iter().flat_map(|v| v.iter().copied()).collect();
    let q_rows = q_flat.len() / width;
    let d_rows = d_flat.len() / width;
    // The fast path is only valid when every row is exactly one `width`-sized
    // window: a stored tensor row may concatenate several of them (the C++
    // writer emits one flat list), and those have to go through `chunks`.
    let uniform = q.iter().all(|v| v.len() == width) && d.iter().all(|v| v.len() == width);
    if !uniform || d_rows == 0 {
        return maxsim_f32_ragged(q, d);
    }

    let dot = |a: &[f32], b: &[f32]| -> f32 {
        let mut acc = f32x8::splat(0.0);
        let mut i = 0usize;
        while i + 8 <= width {
            acc += f32x8::from_slice(&a[i..i + 8]) * f32x8::from_slice(&b[i..i + 8]);
            i += 8;
        }
        let mut sum = acc.reduce_sum();
        while i < width {
            sum += a[i] * b[i];
            i += 1;
        }
        sum
    };

    let mut sum = 0f32;
    for qi in 0..q_rows {
        let qv = &q_flat[qi * width..(qi + 1) * width];
        let mut best = f32::NEG_INFINITY;
        for di in 0..d_rows {
            let dv = &d_flat[di * width..(di + 1) * width];
            let score = dot(qv, dv);
            if score > best {
                best = score;
            }
        }
        if best.is_finite() {
            sum += best;
        }
    }
    sum as f64
}

/// [`maxsim_f32`] for a doc side whose rows are not all `width` wide.
fn maxsim_f32_ragged(q: &[Vec<f32>], d: &[Vec<f32>]) -> f64 {
    use std::simd::{f32x8, num::SimdFloat};

    let dot = |a: &[f32], b: &[f32]| -> f32 {
        let n = a.len().min(b.len());
        let mut acc = f32x8::splat(0.0);
        let mut i = 0usize;
        while i + 8 <= n {
            acc += f32x8::from_slice(&a[i..i + 8]) * f32x8::from_slice(&b[i..i + 8]);
            i += 8;
        }
        let mut sum = acc.reduce_sum();
        while i < n {
            sum += a[i] * b[i];
            i += 1;
        }
        sum
    };
    let mut sum = 0f32;
    for qv in q {
        let w = qv.len();
        if w == 0 {
            continue;
        }
        let mut best = f32::NEG_INFINITY;
        for dv in d {
            if dv.len() < w || dv.len() % w != 0 {
                continue;
            }
            for piece in dv.chunks(w) {
                let score = dot(qv, piece);
                if score > best {
                    best = score;
                }
            }
        }
        if best.is_finite() {
            sum += best;
        }
    }
    sum as f64
}

/// Scores one stored tensor value against the query. A column holding a
/// `TensorArray` (top-level groups are themselves bracketed) scores by the max
/// over its component tensors; a plain tensor uses MaxSim directly.
pub(crate) fn tensor_score(
    q: &[Vec<f64>],
    doc_text: &str,
    col: ElemType,
    qry: ElemType,
    tensor_array: bool,
) -> f64 {
    let leaves = |g: &str| {
        if col == ElemType::Bit {
            parse_bit_leaves(g)
        } else {
            parse_tensor_leaves(g)
        }
    };
    let t = doc_text.trim();
    let inner = t
        .strip_prefix('[')
        .unwrap_or(t)
        .strip_suffix(']')
        .unwrap_or(t);
    if inner.trim().is_empty() {
        return 0.0;
    }
    let groups = split_top_level(inner);
    // A `TENSORARRAY` row holds several tensors, each scored independently; a
    // plain `TENSOR` row is one tensor whose stored form may already be split
    // into `dim`-sized groups.
    if tensor_array {
        groups
            .iter()
            .map(|g| tensor_maxsim(q, &leaves(g), col, qry))
            .fold(f64::NEG_INFINITY, f64::max)
    } else {
        tensor_maxsim(q, &leaves(doc_text), col, qry)
    }
}

/// Splits `s` into lower-cased tokens using the delimiters implied by a
/// full-text analyzer: `Some([])` splits on whitespace, `Some(chars)` splits on
/// those characters only, and `None` uses the standard (alphanumeric) tokeniser.
pub(crate) fn split_words(s: &str, delims: &Option<Vec<char>>) -> Vec<String> {
    let parts: Vec<String> = match delims {
        Some(d) if d.is_empty() => s.split_whitespace().map(str::to_string).collect(),
        Some(d) => s
            .split(|c: char| d.contains(&c))
            .map(str::to_string)
            .collect(),
        None => return standard_tokenize(s),
    };
    parts
        .into_iter()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// The `standard` analyzer's tokenizer, mirroring `tokenizer_impl.cpp` byte for
/// byte. The C++ table is built per **byte**: ASCII alphanumerics and every byte
/// above 127 are `ALLOW` (so UTF-8 bytes stay inside a token, and a `—` does not
/// split one), ASCII whitespace is `SPACE`, and everything else is a one-byte
/// `DELIMITER` token that the analyzer drops. `/` is configured as `UNITE`
/// (`AddUnites("/")`), which the scanner *skips* while continuing the token — but
/// only after the first byte, so a leading `/` is kept. Consequences verified on
/// the engine: `2012/02/14` -> `20120214`, `x/y` -> `xy`,
/// `www.example.com/path` -> `www`+`example`+`compath`.
pub(crate) fn standard_tokenize(s: &str) -> Vec<String> {
    analyzer::tokenize(s, &analyzer::TokenizeConfig::default())
        .into_iter()
        .map(|(token, _, _)| token.to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect()
}

/// Query-side tokens for the `standard` analyzer: one term per position, the
/// one `SearchDriver::GetTermListFromAnalyzer` keeps.
///
/// The analyzer emits a word and, when it differs, its stem at the same
/// offset. The reference folds each offset down to **one** term by taking the
/// shorter of the two and keeping the earlier one on a tie
/// (`search_driver_impl.cpp:154-158`: `if (term.text_.size() <
/// last_term.text_.size())`). Sending the stem unconditionally was a real
/// divergence: `family` stems to `famili`, both six bytes, so the reference
/// searches `family` while the port searched `famili` — different document
/// sets and scores for every word whose stem is not strictly shorter.
pub(crate) fn tokenize_text(s: &str, tokenizer: &TextTokenizer) -> Vec<String> {
    if let Some(cache) = query_cache_handle() {
        if let Some(terms) = cache.cached_text(tokenizer, s) {
            return terms;
        }
        let terms = tokenize_text_uncached(s, tokenizer);
        cache.store_text(tokenizer, s, &terms);
        return terms;
    }
    tokenize_text_uncached(s, tokenizer)
}

fn tokenize_text_uncached(s: &str, tokenizer: &TextTokenizer) -> Vec<String> {
    // A column indexed with a real analyzer (`ik`, `rag-chinese`, `ngram`, …)
    // tokenises the query with that same analyzer (`Analyzer::Analyze`); the
    // delimiter families below are the ones the analyzer reproduces.
    if let Some(terms) = tokenizer.analyze(s) {
        return terms
            .into_iter()
            .map(|term| term.text)
            .filter(|term| !term.is_empty())
            .collect();
    }
    let delims = tokenizer.delims();
    // The C++ default analyzer is `standard` (`index_full_text_impl.cpp:68`) — a
    // `StandardAnalyzer` with `STEM_LANG_ENGLISH` (`analyzer_pool_impl.cpp:266-289`)
    // — so the `None` (standard) case emits the word and its stem at one
    // offset and folds them to the shorter one. `keyword`/`whitespace`(±chars)
    // emit neither and are left alone.
    if delims.is_none() {
        return fold_to_shorter_per_offset(
            tokenizer
                .standard(false)
                .analyze(s)
                .into_iter()
                .map(|t| (t.text, t.word_offset)),
        )
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    }
    split_words(s, delims)
}

/// `SearchDriver::GetTermListFromAnalyzer`: the analyzer emits several terms at
/// one offset (a word and its stem); the query keeps **one**, the shorter of
/// the run, and the earlier one wins a tie (`search_driver_impl.cpp:144-159`).
///
/// The tie matters: `family` and `famili` are both six bytes, so the reference
/// searches the *word* there, and sending the stem instead changed both the
/// matching documents and the score. The terms arrive in offset order.
pub(crate) fn fold_to_shorter_per_offset<I>(terms: I) -> Vec<(String, u32)>
where
    I: IntoIterator<Item = (String, u32)>,
{
    let mut out: Vec<(String, u32)> = Vec::new();
    for (text, offset) in terms {
        match out.last_mut() {
            Some((last_text, last_offset)) if *last_offset == offset => {
                if text.len() < last_text.len() {
                    *last_text = text;
                }
            }
            _ => out.push((text, offset)),
        }
    }
    out
}

/// The **index-side** tokenizer. The C++ `standard` analyzer emits each token
/// *and* its English stem when the two differ; it does not replace the token.
/// The engine's own statistics prove it: for a five-row probe table the C++
/// lengths are 2,4,6,5,4 for token counts 2,3,4,4,2 — every extra term is a
/// stem that differs (`multiple`->`multipl`, `many`->`mani`, `words`->`word`,
/// `another`->`anoth`), and `doc_len_sum` is 21 rather than 15. The query side
/// folds those two forms back to one per offset (see
/// [`fold_to_shorter_per_offset`]), so a boolean query for `second text
/// multiple` scores 3, not 4.
pub(crate) fn tokenize_index_text(s: &str, tokenizer: &TextTokenizer) -> Vec<String> {
    if let Some(terms) = tokenizer.analyze(s) {
        return terms
            .into_iter()
            .map(|term| term.text)
            .filter(|term| !term.is_empty())
            .collect();
    }
    let delims = tokenizer.delims();
    if delims.is_some() {
        return split_words(s, delims);
    }
    tokenizer
        .standard(false)
        .analyze(s)
        .into_iter()
        .map(|t| t.text)
        .collect()
}

/// `(term, position, payload)`. The payload is `Term::payload_`
/// (`index_defines.cppm`): the `rankfeatures` analyzer encodes the feature
/// weight with `SmallFloat::Float122ToUInt16`, every other analyzer leaves it
/// zero. It ends up in the posting's doc-payload slot, which is what
/// `RankFeatureDocIterator` decodes.
pub(crate) fn tokenize_index_terms(s: &str, tokenizer: &TextTokenizer) -> Vec<(String, u32, u16)> {
    if let Some(terms) = tokenizer.analyze(s) {
        return terms
            .into_iter()
            .filter(|term| !term.text.is_empty())
            .map(|term| (term.text, term.word_offset, term.payload))
            .collect();
    }
    let delims = tokenizer.delims();
    if delims.is_some() {
        return split_words(s, delims)
            .into_iter()
            .enumerate()
            .map(|(pos, word)| (word, pos as u32, 0))
            .collect();
    }
    tokenizer
        .standard(false)
        .analyze(s)
        .into_iter()
        .map(|t| (t.text, t.word_offset, t.payload))
        .collect()
}

pub(crate) fn tokenize_index_positions(s: &str, tokenizer: &TextTokenizer) -> Vec<(String, u32)> {
    tokenize_index_terms(s, tokenizer)
        .into_iter()
        .map(|(text, pos, _)| (text, pos))
        .collect()
}

pub(crate) fn tokenize_field_positions(
    s: &str,
    tokenizer: &TextTokenizer,
) -> Result<Vec<(String, u32)>> {
    if !materialization::active() {
        return Ok(tokenize_index_positions(s, tokenizer));
    }
    let terms = tokenize_bounded_index_terms(s, tokenizer)?;
    materialization::reserve_elements::<(String, u32)>(terms.len())?;
    Ok(terms
        .into_iter()
        .map(|(term, pos, _)| (term, pos))
        .collect())
}

pub(crate) fn tokenize_bounded_index_terms(
    s: &str,
    tokenizer: &TextTokenizer,
) -> Result<Vec<(String, u32, u16)>> {
    if !materialization::active() {
        return Ok(tokenize_index_terms(s, tokenizer));
    }

    let mut terms = Vec::new();
    let delims = tokenizer.delims();
    if let Some(delims) = delims.as_ref().filter(|_| tokenizer.analyzer().is_none()) {
        // Delimiter-based analyzers only fold ASCII case. Copy each token
        // straight into the result rather than first collecting the split.
        let words = s.split(|ch: char| {
            if delims.is_empty() {
                ch.is_whitespace()
            } else {
                delims.contains(&ch)
            }
        });
        for (at, word) in words.filter(|word| !word.is_empty()).enumerate() {
            materialization::reserve_elements::<(String, u32, u16)>(1)?;
            materialization::reserve_elements::<u8>(word.len())?;
            terms.push((word.to_ascii_lowercase(), at as u32, 0));
        }
        return Ok(terms);
    }

    let analyzer = tokenizer.analyzer().unwrap_or_default();
    if analyzer.starts_with("ngram") || analyzer.starts_with("sparsegram") {
        // The borrowed gram iterators index the input's Unicode positions
        // before emitting the first term.
        materialization::reserve_elements::<(usize, char)>(s.chars().count())?;
    }
    materialization::reserve_elements::<u8>(s.len().saturating_mul(4))?;
    let mut result = Ok(());
    if tokenizer.for_each_term(s, &mut |term| {
        if result.is_err() || term.text.is_empty() {
            return;
        }
        result = materialization::reserve_elements::<(String, u32, u16)>(1)
            .and_then(|()| materialization::reserve_elements::<u8>(term.text.len()));
        if result.is_ok() {
            terms.push((term.text.to_owned(), term.word_offset, term.payload));
        }
    }) {
        result?;
        return Ok(terms);
    }

    // A dictionary analyzer can have several owned segmentation and token
    // buffers per input position before it can hand any positions back.
    materialization::reserve_elements::<(analyzer::Term, (String, u32, u16), [usize; 4])>(
        s.chars().count().saturating_mul(2),
    )?;
    Ok(tokenize_index_terms(s, tokenizer))
}

/// Byte spans of the standard tokenizer's tokens, with the forms the analyzer
/// emits for each (the word and, when it differs, its stem).
pub(crate) fn standard_token_spans(text: &str) -> Vec<(usize, usize, String, Option<String>)> {
    pub(crate) const ALLOW: u8 = 0;
    pub(crate) const DELIM: u8 = 1;
    pub(crate) const SPACE: u8 = 2;
    fn kind(b: u8) -> u8 {
        if b > 127 || b.is_ascii_alphanumeric() {
            ALLOW
        } else if b.is_ascii_whitespace() {
            SPACE
        } else {
            // The highlighter's analyzer splits on `/` (measured: the expected
            // output marks `anarchism` inside `com/anarchism-a-…`), unlike the
            // index analyzer which unites it.
            DELIM
        }
    }
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && kind(bytes[i]) == SPACE {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        if kind(bytes[i]) == DELIM {
            i += 1;
            continue;
        }
        let start = i;
        let mut tok = vec![bytes[i]];
        i += 1;
        while i < bytes.len() {
            match kind(bytes[i]) {
                SPACE | DELIM => break,
                ALLOW => {
                    tok.push(bytes[i]);
                    i += 1;
                }
                _ => i += 1,
            }
        }
        let word = String::from_utf8_lossy(&tok).to_ascii_lowercase();
        let stem = stem_english(&word);
        let stem = if stem != word { Some(stem) } else { None };
        out.push((start, i, word, stem));
    }
    out
}

/// Annotates the query-term occurrences of `text` with `<em>…</em>`, keeping
/// only the sentences that contain a hit and joining them with `" ... "`
/// (`Highlighter::GetHighlight` / `ApplyHighlights`).
pub(crate) fn highlight_text(text: &str, qterms: &[String], delims: &Option<Vec<char>>) -> String {
    if qterms.is_empty() || text.is_empty() {
        return text.to_string();
    }
    // `Highlighter::GetASCIIWordHighlight` scans the document's token stream and
    // keeps the terms the query produced (`highlighter_impl.cpp:72-76`); the set
    // is the port's equivalent of the reference's `std::find` over the query
    // list, in O(1) per token instead of O(query terms).
    let query: std::collections::HashSet<&str> = qterms.iter().map(String::as_str).collect();
    let mut matches: Vec<(usize, usize)> = Vec::new();
    if delims.is_none() {
        for (start, end, word, stem) in standard_token_spans(text) {
            let hit =
                query.contains(word.as_str()) || stem.as_deref().is_some_and(|s| query.contains(s));
            if hit {
                matches.push((start, end));
            }
        }
    } else {
        // The delimiter families (keyword / whitespace[-chars]) highlight whole
        // tokens, exactly like `GetASCIIWordHighlight` with that analyzer: a
        // substring that is not a token of its own is not a match.
        for (start, end, word) in delim_token_spans(text, delims.as_deref().unwrap_or(&[])) {
            if query.contains(word.as_str()) {
                matches.push((start, end));
            }
        }
    }
    apply_highlight_matches(text, matches)
}

/// The delimiter analyzers' tokens with their byte spans:
/// `Some([])` (a `keyword` field) splits on whitespace, `Some(chars)` on those
/// characters, and every token is compared lower-cased - the same tokenisation
/// [`split_words`] does, with offsets kept so the highlighter can mark them.
pub(crate) fn delim_token_spans(text: &str, delims: &[char]) -> Vec<(usize, usize, String)> {
    let is_delim = |c: char| {
        if delims.is_empty() {
            c.is_whitespace()
        } else {
            delims.contains(&c)
        }
    };
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (at, ch) in text.char_indices() {
        if is_delim(ch) {
            if let Some(from) = start.take() {
                out.push((from, at, text[from..at].to_ascii_lowercase()));
            }
        } else if start.is_none() {
            start = Some(at);
        }
    }
    if let Some(from) = start {
        out.push((from, text.len(), text[from..].to_ascii_lowercase()));
    }
    out
}

/// The analyzer `PhysicalProject` highlights a full-text field with. The
/// reference binds `rag-coarse` to every highlighted field, whatever analyzer
/// its index was created with (`bound_select_statement_impl.cpp:302`), and
/// enables positions on it (`physical_project_impl.cpp:120-129`): only then are
/// a term's `word_offset`/`end_offset` byte offsets into the text. The field's
/// own analyzer cannot stand in. Without positions RAG reports the term's
/// ordinal and 0, the other families report ordinals, and fine-grained RAG
/// reports the length of the normalized token, not of its text.
///
/// Fails the statement when the RAG resources cannot be loaded, as the reference
/// does (`physical_project_impl.cpp:121-123`); see [`rag_load_error`].
pub(crate) fn highlight_analyzer() -> Result<analyzer::Analyzer> {
    let mut rag = analyzer::AnalyzerPool::instance()
        .get_rag_coarse()
        .map_err(rag_load_error)?;
    // The pool hands out a copy of its prototype, so this never reaches the
    // analyzer an index or a query uses.
    rag.set_enable_position(true);
    Ok(analyzer::Analyzer::Rag(rag))
}

/// `RAGAnalyzer::Load`'s status as the reference words it: 3079 with the bare
/// path of a missing resource, or with the fixed text for the resource that did
/// not load (`rag_analyzer_impl.cpp:823-892`). A poisoned pool has no
/// counterpart there and is not an analyzer file error.
pub(crate) fn rag_load_error(error: analyzer::RagError) -> Error {
    match error {
        analyzer::RagError::MissingFile(path) => {
            Error::InvalidAnalyzerFile(path.display().to_string())
        }
        analyzer::RagError::Load { reference, .. } => {
            Error::InvalidAnalyzerFile(reference.to_string())
        }
        analyzer::RagError::Poisoned => Error::Unexpected(error.to_string()),
    }
}

/// `Highlighter::GetHighlight`: analyses the query and the document with
/// `analyzer`. ASCII query terms match the analyzer's own token stream
/// (`GetASCIIWordHighlight`); non-ASCII terms match as substrings
/// (`GetUnicodeWordHighlight`).
pub fn highlight_with_analyzer(
    query: &str,
    raw_text: &str,
    analyzer: &analyzer::Analyzer,
) -> String {
    if query.is_empty() || raw_text.is_empty() {
        return raw_text.to_string();
    }
    let query_terms: Vec<String> = analyzer_terms(analyzer, query)
        .into_iter()
        .map(|term| term.text)
        .collect();
    let (ascii, unicode): (Vec<&String>, Vec<&String>) =
        query_terms.iter().partition(|term| term.is_ascii());
    let ascii_set: std::collections::HashSet<&str> = ascii.iter().map(|t| t.as_str()).collect();
    let mut matches: Vec<(usize, usize)> = Vec::new();
    if !ascii_set.is_empty() {
        for term in analyzer_terms(analyzer, raw_text) {
            if ascii_set.contains(term.text.as_str()) {
                matches.push((term.word_offset as usize, term.end_offset as usize));
            }
        }
    }
    // Only the RAG analyzer composes its query terms to NFC.
    let mut nfc_map = analyzer::NfcPositionMap::default();
    let nfc_text = if unicode.is_empty() || !matches!(analyzer, analyzer::Analyzer::Rag(_)) {
        None
    } else {
        analyzer::normalize_nfc(raw_text, Some(&mut nfc_map))
    };
    for term in unicode {
        let mut from = 0usize;
        while let Some(offset) = raw_text[from..].find(term.as_str()) {
            let start = from + offset;
            matches.push((start, start + term.len()));
            from = next_char_boundary(raw_text, start);
        }
        // Query terms are NFC; a decomposed document only matches once
        // composed. Hits map back to raw bytes; the merge folds duplicates.
        if let Some(nfc_text) = nfc_text.as_deref() {
            let mut from = 0usize;
            while let Some(offset) = nfc_text[from..].find(term.as_str()) {
                let start = from + offset;
                let (a, b) = (
                    nfc_map.start[start] as usize,
                    nfc_map.end[start + term.len()] as usize,
                );
                if a < b {
                    matches.push((a, b));
                }
                from = next_char_boundary(nfc_text, start);
            }
        }
    }
    apply_highlight_matches(raw_text, matches)
}

pub(crate) fn analyzer_terms(analyzer: &analyzer::Analyzer, text: &str) -> Vec<analyzer::Term> {
    analyzer.analyze(text)
}

/// The byte offset after the character starting at `at`; substring search
/// advances by one character so a multi-byte UTF-8 sequence is never split.
pub(crate) fn next_char_boundary(text: &str, at: usize) -> usize {
    text[at..]
        .chars()
        .next()
        .map_or(at + 1, |c| at + c.len_utf8())
}

/// `Highlighter::ApplyHighlights`: merges overlapping spans and keeps only the
/// sentences containing a hit, joining the kept sentences with `" ... "`.
pub(crate) fn apply_highlight_matches(text: &str, mut matches: Vec<(usize, usize)>) -> String {
    if matches.is_empty() {
        return text.to_string();
    }
    // Checked before the merge, which would fold a reversed span into its
    // neighbour instead of failing on it. `is_char_boundary` is false past the
    // end, so this also keeps every span inside the text.
    debug_assert!(
        matches
            .iter()
            .all(|&(a, b)| a <= b && text.is_char_boundary(a) && text.is_char_boundary(b)),
        "highlight spans must be character ranges of the text: {matches:?}"
    );
    matches.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in matches {
        match merged.last_mut() {
            Some((_, last_end)) if a <= *last_end => *last_end = (*last_end).max(b),
            _ => merged.push((a, b)),
        }
    }
    let mut out = String::new();
    let mut pos = 0usize;
    let mut prev_highlighted = true;
    for sentence in split_sentences(text) {
        let end = pos + sentence.len();
        let rel: Vec<(usize, usize)> = merged
            .iter()
            .filter(|(a, b)| *a >= pos && *b <= end)
            .map(|(a, b)| (a - pos, b - pos))
            .collect();
        let highlighted = !rel.is_empty();
        if highlighted {
            let mut last = 0usize;
            for (a, b) in rel {
                out.push_str(&sentence[last..a]);
                out.push_str("<em>");
                out.push_str(&sentence[a..b]);
                out.push_str("</em>");
                last = b;
            }
            out.push_str(&sentence[last..]);
        } else if prev_highlighted {
            out.push_str(" ... ");
        }
        prev_highlighted = highlighted;
        pos = end;
    }
    out
}

/// `SentenceSplitter` (`rag_analyzer_impl.cpp`): splits after
/// ` *[\.\?!]['"\)\]]* *`, keeping the terminator and its trailing quotes and
/// spaces in the sentence that precedes them. The sentences cover the whole
/// text, so a sentence's offset is the sum of the lengths before it.
pub(crate) fn split_sentences(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut start = 0usize;
    // Where the next sentence begins: at `start`, or at 0 while the text has
    // had nothing but terminators.
    let mut sentence_start = 0usize;
    while start < b.len() {
        let mut found: Option<(usize, usize)> = None;
        let mut k = start;
        while k < b.len() {
            let mut j = k;
            while j < b.len() && b[j] == b' ' {
                j += 1;
            }
            if j < b.len() && matches!(b[j], b'.' | b'?' | b'!') {
                let mut e = j + 1;
                while e < b.len() && matches!(b[e], b'\'' | b'"' | b')' | b']') {
                    e += 1;
                }
                while e < b.len() && b[e] == b' ' {
                    e += 1;
                }
                found = Some((k, e));
                break;
            }
            k += 1;
        }
        match found {
            Some((ms, me)) => {
                if ms > start {
                    out.push(text[sentence_start..me].to_string());
                    sentence_start = me;
                } else if let Some(previous) = out.last_mut() {
                    previous.push_str(&text[start..me]);
                    sentence_start = me;
                }
                start = me;
            }
            None => break,
        }
    }
    if sentence_start < b.len() {
        out.push(text[sentence_start..].to_string());
    }
    out
}

/// The C++ default analyzer's English stemmer (`STEM_LANG_ENGLISH`).
pub(crate) static ENGLISH_STEMMER: std::sync::OnceLock<rust_stemmers::Stemmer> =
    std::sync::OnceLock::new();

pub(crate) fn stem_english(token: &str) -> String {
    let s = ENGLISH_STEMMER
        .get_or_init(|| rust_stemmers::Stemmer::create(rust_stemmers::Algorithm::English));
    s.stem(token).to_string()
}

/// Counts the occurrences of a phrase at consecutive positions, straight from
/// the terms' position lists: a start position counts when `unit[k]` sits at
/// `start + k` in every term's list. This is the same count a position map
/// answers, without building the map - the phrase path scores one document at
/// a time and the map was an allocation per document.
pub(crate) fn phrase_freq_lists(lists: &[Vec<u32>], unit_len: usize) -> usize {
    if unit_len == 0 || lists.len() < unit_len {
        return 0;
    }
    let mut n = 0usize;
    for &start in &lists[0] {
        let mut ok = true;
        for (k, list) in lists.iter().enumerate().take(unit_len).skip(1) {
            if list.binary_search(&(start + k as u32)).is_err() {
                ok = false;
                break;
            }
        }
        if ok {
            n += 1;
        }
    }
    n
}

/// A sloppy phrase's frequency: `PhraseDocIterator::GetSloppyPhraseMatchData`
/// (`phrase_doc_iterator_impl.cpp:238-368`), Lucene's `SloppyPhraseMatcher`.
///
/// `lists[i]` is term `i`'s ascending position list in the document. A solution
/// picks one position per term; with `phrase_pos_i = term_pos_i - i` it is
/// acceptable when `max(phrase_pos) - min(phrase_pos) <= slop`, and it
/// contributes `1 / (1 + matchLength)` where `matchLength` is that spread. The
/// frequency is the sum over the solutions.
///
/// The reference walks the solutions as a DFS over the terms, starting each
/// level at the first position that can still reach the previous level's
/// `min_phrase_pos` (`lower_bound` in `:321-324`) and backtracking when the
/// spread exceeds the slop (`:297-300`).
pub(crate) fn phrase_freq_lists_sloppy(lists: &[Vec<u32>], unit_len: usize, slop: u32) -> f32 {
    if unit_len == 0 || lists.len() < unit_len || lists[0].is_empty() {
        return 0.0;
    }
    if slop == 0 {
        return phrase_freq_lists(lists, unit_len) as f32;
    }
    struct Step {
        pos_i: usize,
        term_pos_idx: usize,
        min_phrase_pos: i64,
        max_phrase_pos: i64,
    }
    let slop = i64::from(slop);
    let mut steps: Vec<Step> = Vec::with_capacity(unit_len);
    steps.push(Step {
        pos_i: 0,
        term_pos_idx: 0,
        min_phrase_pos: 0,
        max_phrase_pos: 0,
    });
    let mut tf = 0.0f32;
    while !steps.is_empty() {
        // `CalibrateLastStep`: the spread of the prefix ending at the last step.
        // `too_low` says the position is behind the window the prefix allows, so
        // the same term's *next* occurrence may still fit and only this level
        // advances; an exhausted list or an over-high position unwinds a level.
        let (ok, too_low) = {
            let at = steps.len() - 1;
            let pos_i = steps[at].pos_i;
            let term_pos_idx = steps[at].term_pos_idx;
            match lists[pos_i].get(term_pos_idx) {
                None => (false, false),
                Some(&position) => {
                    let phrase_pos = i64::from(position) - pos_i as i64;
                    if pos_i == 0 {
                        steps[at].min_phrase_pos = phrase_pos;
                        steps[at].max_phrase_pos = phrase_pos;
                        (true, false)
                    } else {
                        let (prev_min, prev_max) = {
                            let prev = &steps[at - 1];
                            (prev.min_phrase_pos, prev.max_phrase_pos)
                        };
                        // A position below `prev_max - slop` cannot join the
                        // prefix (the spread would exceed the slop), and only a
                        // **larger** position of this same term can, so the level
                        // advances instead of unwinding. The bound is the prefix's
                        // high end - a position between `prev_max - slop` and
                        // `prev_min` still fits, and unwinding there would drop
                        // every later occurrence that does.
                        if phrase_pos < prev_max - slop {
                            (false, true)
                        } else {
                            let min = phrase_pos.min(prev_min);
                            let max = phrase_pos.max(prev_max);
                            steps[at].min_phrase_pos = min;
                            steps[at].max_phrase_pos = max;
                            (max - min <= slop, false)
                        }
                    }
                }
            }
        };
        if ok {
            if steps.len() == unit_len {
                let step = steps.last().expect("non-empty");
                let match_length = (step.max_phrase_pos - step.min_phrase_pos) as f32;
                tf += 1.0 / (1.0 + match_length);
                steps.last_mut().expect("non-empty").term_pos_idx += 1;
            } else {
                let pos_i = steps.len();
                let begin = steps[pos_i - 1].min_phrase_pos - slop + pos_i as i64;
                let term_pos_idx =
                    lists[pos_i].partition_point(|&position| i64::from(position) < begin);
                steps.push(Step {
                    pos_i,
                    term_pos_idx,
                    min_phrase_pos: 0,
                    max_phrase_pos: 0,
                });
            }
        } else if too_low {
            // The position is behind the prefix's window: the next occurrence of
            // the same term is the only way forward, so advance this level and
            // keep the prefix calibrated.
            steps.last_mut().expect("non-empty").term_pos_idx += 1;
        } else {
            steps.pop();
            if steps.is_empty() {
                break;
            }
            if steps.len() != unit_len {
                steps.last_mut().expect("non-empty").term_pos_idx += 1;
            }
        }
    }
    tf
}

/// Splits a field-query group body into terms, keeping a quoted phrase together
/// and dropping the quote marks (`doc:"a b" doc2:c` -> `["doc:a b", "doc2:c"]`).
pub(crate) fn split_query_terms(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for c in s.chars() {
        match c {
            '"' => in_quote = !in_quote,
            c if c.is_whitespace() && !in_quote => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Splits a `MATCH TEXT` query into scoring units, keeping quoted groups
/// together: `"second default text"` is one phrase unit that only matches where
/// its tokens sit at consecutive positions, while bare words are single-term
/// units. `term^2.0` boosts are stripped here — boosts are applied per field.
/// Splits a query into `(is_phrase, text, boost, slop)` units.
///
/// `"a b"~2` is one phrase unit with slop 2 (`PhraseQueryNode::slop_`); the
/// `~N` is consumed here instead of becoming a term, which the reference's
/// lexer does the same way (`search_driver`'s Lucene syntax). A `~` after a
/// bare term is left alone: this port has no fuzzy query, matching the
/// reference, whose `QueryNodeType` has no fuzzy node.
pub(crate) fn query_units(query: &str) -> Vec<(bool, String, f64, u32)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut was_quoted = false;
    let flush = |cur: &mut String, quoted: &mut bool, out: &mut Vec<(bool, String)>| {
        if !cur.is_empty() {
            out.push((*quoted, std::mem::take(cur)));
            *quoted = false;
        }
    };
    for c in query.chars() {
        match c {
            '"' => {
                flush(&mut cur, &mut was_quoted, &mut out);
                in_quote = !in_quote;
            }
            c if c.is_whitespace() && !in_quote => flush(&mut cur, &mut was_quoted, &mut out),
            c => {
                if in_quote {
                    was_quoted = true;
                }
                cur.push(c);
            }
        }
    }
    flush(&mut cur, &mut was_quoted, &mut out);
    let mut units: Vec<(bool, String, u32)> = Vec::with_capacity(out.len());
    for (quoted, text) in out {
        // `"a b"~2`: the slop belongs to the quoted unit before it. The lexer
        // leaves the `~2` as its own token, so it is folded back here.
        if let Some(digits) = text.strip_prefix('~') {
            if let (Ok(slop), Some(previous)) = (digits.parse::<u32>(), units.last_mut()) {
                if previous.0 {
                    previous.2 = slop;
                    continue;
                }
            }
        }
        units.push((quoted, text, 0));
    }
    units
        .into_iter()
        .map(|(quoted, text, slop)| {
            // `term^2.0` boosts that one unit.
            let (text, boost) = match text.split_once('^') {
                Some((text, boost)) => (text.to_string(), boost.parse::<f64>().unwrap_or(1.0)),
                None => (text, 1.0),
            };
            (quoted, text, boost, slop)
        })
        .collect()
}

/// One field named by a column-less query tree: its schema index, the
/// tokeniser implied by its analyzer, its per-term document frequency and its
/// average document length.
pub(crate) struct FieldGroupField {
    pub(crate) name: String,
    pub(crate) ci: usize,
    pub(crate) tokenizer: TextTokenizer,
    pub(crate) df: HashMap<String, usize>,
    pub(crate) avg_len: f64,
}

impl FieldGroupField {
    /// `keyword` / `whitespace` fields split on whitespace and score a constant
    /// boost per matching document (the named-column path's `keyword_field`).
    pub(crate) fn keyword(&self) -> bool {
        self.tokenizer.keyword()
    }
}

/// Depth-first list of the columns a query tree names (`GetQueryColumnsTerms`).
pub(crate) fn collect_query_columns(node: &QueryNode, out: &mut Vec<String>) {
    match node {
        QueryNode::Keyword { column, .. } => {
            if !out.contains(column) {
                out.push(column.clone());
            }
        }
        QueryNode::Term(term) => {
            if !out.contains(&term.column) {
                out.push(term.column.clone());
            }
        }
        QueryNode::Phrase(phrase) => {
            if !out.contains(&phrase.column) {
                out.push(phrase.column.clone());
            }
        }
        QueryNode::And(children)
        | QueryNode::Or(children)
        | QueryNode::Not(children)
        | QueryNode::AndNot(children) => {
            for child in children {
                collect_query_columns(child, out);
            }
        }
    }
}

/// The tree's `(column, term)` leaves, or `None` when it negates.
///
/// A `NOT doc:x` clause matches the documents that do **not** hold `x`, so the
/// union of the leaves' postings would drop exactly the documents it selects;
/// such a query keeps the full scan.
pub(crate) fn query_leaf_terms(tree: &QueryNode) -> Option<Vec<(String, String)>> {
    fn walk(node: &QueryNode, out: &mut Vec<(String, String)>) -> bool {
        match node {
            QueryNode::Keyword { column, terms, .. } => {
                out.extend(terms.iter().map(|t| (column.clone(), t.clone())));
                true
            }
            QueryNode::Term(term) => {
                out.push((term.column.clone(), term.term.clone()));
                true
            }
            QueryNode::Phrase(phrase) => {
                for term in &phrase.terms {
                    out.push((phrase.column.clone(), term.clone()));
                }
                true
            }
            QueryNode::And(children) | QueryNode::Or(children) => {
                children.iter().all(|child| walk(child, out))
            }
            QueryNode::Not(_) | QueryNode::AndNot(_) => false,
        }
    }
    let mut out = Vec::new();
    walk(tree, &mut out).then_some(out)
}

/// Number of leaf terms in the tree, the denominator of
/// `minimum_should_match` when it is given as a percentage.
pub(crate) fn query_term_count(node: &QueryNode) -> usize {
    match node {
        QueryNode::Keyword { .. } => 0,
        QueryNode::Term(_) => 1,
        QueryNode::Phrase(phrase) => phrase.terms.len(),
        QueryNode::And(children)
        | QueryNode::Or(children)
        | QueryNode::Not(children)
        | QueryNode::AndNot(children) => children.iter().map(query_term_count).sum(),
    }
}

/// Phrase occurrences at consecutive positions. Both a word and its stem share
/// a position, so a position matches any of its forms.
pub(crate) fn field_phrase_freq(tokens: &[(String, u32)], terms: &[String]) -> usize {
    if terms.is_empty() {
        return 0;
    }
    let mut at: HashMap<u32, Vec<&str>> = HashMap::new();
    for (term, position) in tokens {
        at.entry(*position).or_default().push(term.as_str());
    }
    let mut count = 0usize;
    for (start, forms) in &at {
        if !forms.iter().any(|form| *form == terms[0]) {
            continue;
        }
        if terms.iter().enumerate().skip(1).all(|(k, term)| {
            at.get(&(start + k as u32))
                .map(|forms| forms.iter().any(|form| form == term))
                .unwrap_or(false)
        }) {
            count += 1;
        }
    }
    count
}

/// Scores one document against the parsed tree. Returns the score and the
/// number of matched leaf terms (for `minimum_should_match`), or `None` when
/// the document matches no branch.
pub(crate) fn eval_field_query_node(
    node: &QueryNode,
    fields: &[FieldGroupField],
    tokens: &[Vec<(String, u32)>],
    n_docs: usize,
    delta_term: f64,
    delta_phrase: f64,
    // `(k1, b)` from `bm25_param_k1` / `bm25_param_b`
    // (`bound_select_statement_impl.cpp:239-252`).
    bm25: (f64, f64),
) -> Option<(f64, usize)> {
    let (k1, b) = bm25;
    match node {
        QueryNode::Keyword {
            column,
            terms,
            boost,
        } => {
            let fi = fields.iter().position(|field| &field.name == column)?;
            tokens[fi]
                .iter()
                .any(|(token, _)| terms.contains(token))
                .then_some((f64::from(*boost), 0))
        }
        QueryNode::Term(term) => {
            let fi = fields.iter().position(|field| field.name == term.column)?;
            let field = &fields[fi];
            let tf = tokens[fi]
                .iter()
                .filter(|(token, _)| *token == term.term)
                .count();
            if tf == 0 {
                return None;
            }
            let score = if field.keyword() {
                f64::from(term.boost)
            } else {
                let df = field.df.get(&term.term).copied().unwrap_or(0).max(1) as f64;
                let idf = (1.0 + (n_docs as f64 - df + 0.5) / (df + 0.5)).ln();
                let len = tokens[fi].len() as f64;
                let tf = tf as f64;
                let norm = (k1 + 1.0) * tf / (tf + k1 * (1.0 - b + b * len / field.avg_len));
                idf * (norm + delta_term) * f64::from(term.boost)
            };
            Some((score, 1))
        }
        QueryNode::Phrase(phrase) => {
            let fi = fields
                .iter()
                .position(|field| field.name == phrase.column)?;
            let field = &fields[fi];
            let freq = field_phrase_freq(&tokens[fi], &phrase.terms);
            if freq == 0 {
                return None;
            }
            let score = if field.keyword() {
                f64::from(phrase.boost)
            } else {
                let idf_sum: f64 = phrase
                    .terms
                    .iter()
                    .map(|term| {
                        let df = field.df.get(term).copied().unwrap_or(0).max(1) as f64;
                        (1.0 + (n_docs as f64 - df + 0.5) / (df + 0.5)).ln()
                    })
                    .sum();
                let len = tokens[fi].len() as f64;
                let tf = freq as f64;
                let norm = (k1 + 1.0) * tf / (tf + k1 * (1.0 - b + b * len / field.avg_len));
                idf_sum * (norm + delta_phrase) * f64::from(phrase.boost)
            };
            Some((score, phrase.terms.len()))
        }
        QueryNode::And(children) => {
            let (mut score, mut units) = (0.0, 0);
            for child in children {
                let (child_score, child_units) = eval_field_query_node(
                    child,
                    fields,
                    tokens,
                    n_docs,
                    delta_term,
                    delta_phrase,
                    bm25,
                )?;
                score += child_score;
                units += child_units;
            }
            Some((score, units))
        }
        QueryNode::Or(children) => {
            let (mut score, mut units) = (0.0, 0);
            let mut matched = false;
            for child in children {
                if let Some((child_score, child_units)) = eval_field_query_node(
                    child,
                    fields,
                    tokens,
                    n_docs,
                    delta_term,
                    delta_phrase,
                    bm25,
                ) {
                    matched = true;
                    score += child_score;
                    units += child_units;
                }
            }
            matched.then_some((score, units))
        }
        QueryNode::AndNot(children) => {
            let mut iter = children.iter();
            let (score, units) = eval_field_query_node(
                iter.next()?,
                fields,
                tokens,
                n_docs,
                delta_term,
                delta_phrase,
                bm25,
            )?;
            for child in iter {
                if eval_field_query_node(
                    child,
                    fields,
                    tokens,
                    n_docs,
                    delta_term,
                    delta_phrase,
                    bm25,
                )
                .is_some()
                {
                    return None;
                }
            }
            Some((score, units))
        }
        QueryNode::Not(_) => None,
    }
}

/// A `MATCH TEXT ('', '(doc:"a b")^4.5 (doc2:c doc2:d)^3', …)` clause names its
/// fields inside the query string. Returns one entry per group: its boost and
/// the `(field, term)` pairs. `None` when no group names a field, so ordinary
/// queries are unaffected.
#[allow(clippy::type_complexity)]
pub(crate) fn parse_field_query(q: &str) -> Option<Vec<(f64, Vec<(String, String)>)>> {
    let chars: Vec<char> = q.chars().collect();
    let mut i = 0;
    let mut groups: Vec<(f64, Vec<(String, String)>)> = Vec::new();
    let mut any_field = false;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let body: String = if chars[i] == '(' {
            let start = i + 1;
            let mut depth = 1;
            i += 1;
            while i < chars.len() {
                match chars[i] {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            let inner: String = chars[start..i.min(chars.len())].iter().collect();
            if i < chars.len() {
                i += 1; // skip ')'
            }
            inner
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[start..i].iter().collect()
        };
        // optional `^<boost>`
        let mut boost = 1.0f64;
        if i < chars.len() && chars[i] == '^' {
            i += 1;
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            boost = chars[start..i]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(1.0);
        }
        let mut terms: Vec<(String, String)> = Vec::new();
        for raw in split_query_terms(&body) {
            match raw.split_once(':') {
                Some((f, t)) if !f.is_empty() => {
                    any_field = true;
                    terms.push((f.to_string(), t.trim().to_string()));
                }
                _ => terms.push((String::new(), raw)),
            }
        }
        groups.push((boost, terms));
    }
    if any_field {
        Some(groups)
    } else {
        None
    }
}

/// Parses a `topn=<n>` value out of a trailing parameter string.
pub(crate) fn parse_topn_param(p: &str) -> Option<usize> {
    let idx = p.to_ascii_lowercase().find("topn")?;
    let rest = &p[idx + 4..];
    let eq = rest.find('=')?;
    let digits: String = rest[eq + 1..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Reads one `key=value` out of a `;`-separated option string
/// (`'topn=10;default_field=body'`). The key is matched case-insensitively and
/// the value is trimmed, as every other option reader in this module does.
pub(crate) fn search_option(params: &str, key: &str) -> Option<String> {
    params
        .split(';')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Returns `(similarity, distance)` for the given metric.
pub(crate) fn vector_score(q: &[f64], v: &[f64], metric: &str) -> (f64, f64) {
    let dot: f64 = q.iter().zip(v).map(|(a, b)| a * b).sum();
    let nq: f64 = q.iter().map(|a| a * a).sum::<f64>().sqrt();
    let nv: f64 = v.iter().map(|a| a * a).sum::<f64>().sqrt();
    match metric {
        "ip" => (dot, -dot),
        "cosine" => {
            let c = if nq > 0.0 && nv > 0.0 {
                dot / (nq * nv)
            } else {
                0.0
            };
            (c, 1.0 - c)
        }
        "hamming" => {
            // Hamming distance: the number of differing positions.
            let d = q
                .iter()
                .zip(v)
                .filter(|(a, b)| (**a != 0.0) != (**b != 0.0))
                .count() as f64;
            (1.0 / (1.0 + d), d)
        }
        _ => {
            // `l2` reports the *squared* Euclidean distance (no square root).
            let d: f64 = q.iter().zip(v).map(|(a, b)| (a - b) * (a - b)).sum();
            (1.0 / (1.0 + d), d)
        }
    }
}

/// [`vector_score`] over `f32` vectors: the rerank fast path decodes the stored
/// embedding as `f32` (no text round trip) and scores it here.
///
/// The values are the block's own `f32` - the text [`vector_score`] reads is a
/// rendering of exactly these bits - and `l2` goes through the reference's
/// `F32L2` SIMD kernel (`index::vector::l2_sq`), so a distance can differ from
/// the text path in the last bits of the sum, as the reference's SIMD path does.
pub(crate) fn vector_score_f32(q: &[f32], v: &[f32], metric: &str) -> (f64, f64) {
    match metric {
        "ip" => {
            let dot: f64 = q
                .iter()
                .zip(v)
                .map(|(a, b)| f64::from(*a) * f64::from(*b))
                .sum();
            (dot, -dot)
        }
        "cosine" => {
            let mut dot = 0.0f64;
            let mut nq = 0.0f64;
            let mut nv = 0.0f64;
            for (a, b) in q.iter().zip(v) {
                let (a, b) = (f64::from(*a), f64::from(*b));
                dot += a * b;
                nq += a * a;
                nv += b * b;
            }
            let (nq, nv) = (nq.sqrt(), nv.sqrt());
            let c = if nq > 0.0 && nv > 0.0 {
                dot / (nq * nv)
            } else {
                0.0
            };
            (c, 1.0 - c)
        }
        "hamming" => {
            // The same rule as [`vector_score`]: a position counts when one side
            // is zero and the other is not. A `BIT` column's widened body is
            // exactly 0/1, so this cannot rely on `l2_sq` agreeing with it - the
            // query is whatever the statement wrote (`[0,0,2]` is legal).
            let d = q
                .iter()
                .zip(v)
                .filter(|(a, b)| (**a != 0.0) != (**b != 0.0))
                .count() as f64;
            (1.0 / (1.0 + d), d)
        }
        _ => {
            // `l2` reports the squared distance and needs neither the dot product
            // nor either norm - `vector_score` computes them for every metric,
            // which is four passes over a row where one does.
            let d = f64::from(index::vector::l2_sq(q, v));
            (1.0 / (1.0 + d), d)
        }
    }
}

pub(crate) fn sort_rows(rows: &mut [Vec<Value>], keys: &[(expression::Expr, bool)]) {
    // A stable sort: rows that tie on every key keep their input order, which is
    // the C++ `CompareTwoRowAndPreferLeft` rule.
    rows.sort_by(|a, b| compare_rows(a, b, keys));
}

/// The ORDER BY comparison shared by the stage pipeline, `PhysicalSort` and
/// `PhysicalTop`, so every path orders rows identically.
pub(crate) fn compare_rows(
    a: &[Value],
    b: &[Value],
    keys: &[(expression::Expr, bool)],
) -> std::cmp::Ordering {
    for (key, asc) in keys {
        let x = key.eval(a);
        let y = key.eval(b);
        let (x, y) = (&x, &y);
        // NULLs order before every non-NULL (so ASC → NULLS FIRST, and the
        // reverse below gives DESC → NULLS LAST).
        let mut ord = match (x, y) {
            (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
            (Value::Null, _) => std::cmp::Ordering::Less,
            (_, Value::Null) => std::cmp::Ordering::Greater,
            // Fall back to a textual comparison for mixed types so the order
            // stays total (e.g. an int beside a non-numeric string).
            _ => x
                .partial_cmp_value(y)
                .unwrap_or_else(|| x.to_slt_string().cmp(&y.to_slt_string())),
        };
        if !*asc {
            ord = ord.reverse();
        }
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

/// Recursively collects the files under `dir`, sorted. A missing directory has
/// no files.
pub(crate) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else if path.is_file() {
            out.push(path);
        }
    }
    out.sort();
    out
}

impl BgTask for CleanupTask {
    fn name(&self) -> &str {
        "CleanupTask"
    }

    fn run(self: Box<Self>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move {
            if let Some(engine) = self.engine.upgrade() {
                if let Err(error) = engine.cleanup().await {
                    common::log_error!("background cleanup failed: {error}");
                }
            }
        })
    }
}

impl BgTask for OptimizeTask {
    fn name(&self) -> &str {
        "OptimizeTask"
    }

    fn run(self: Box<Self>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move {
            if let Some(engine) = self.engine.upgrade() {
                if let Err(error) = engine.optimize_indexes_async().await {
                    common::log_error!("background optimize failed: {error}");
                }
            }
        })
    }
}

impl BgTask for SpannRebuildTask {
    fn name(&self) -> &str {
        "SpannRebuildTask"
    }

    fn run(self: Box<Self>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move {
            let Some(engine) = self.engine.upgrade() else {
                return;
            };
            let table = self.table;
            let index = self.index;
            let table_id = self.table_id;
            let ts = self.ts;
            // The rebuild streams a whole segment's column: it belongs on the
            // blocking pool, where it cannot hold a query's worker for minutes.
            // The rebuild owns the segment for as long as it runs: the set is
            // what keeps the next checkpoint from queueing the same build, so
            // it is cleared however this task ends.
            let guard = InflightRebuild {
                engine: engine.clone_owned(),
                key: (table_id, index.clone()),
            };
            let joined: std::result::Result<(), common::Error> = engine
                .publish_index_chunks_forced(&table, table_id, (index.as_str(), ts))
                .await;
            drop(guard);
            match joined {
                Ok(()) => {}
                Err(error) => common::log_error!("background spann rebuild failed: {error}"),
            }
        })
    }
}

/// Clears a segment's `spann_builds_inflight` entry when the rebuild ends.
struct InflightRebuild {
    engine: Engine,
    key: (u64, String),
}

impl Drop for InflightRebuild {
    fn drop(&mut self) {
        if let Ok(mut inflight) = self.engine.spann_builds_inflight.lock() {
            inflight.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod float_format_ut {
    use super::{fmt_f32_cpp, fmt_f64_cpp};

    /// `std::to_chars` (`std::format("{}")`) spells these; the fvecs fixture
    /// in `test/sql/dml/import` compares against the engine byte for byte.
    #[test]
    fn the_shortest_form_matches_std_to_chars() {
        assert_eq!(fmt_f32_cpp(1.0), "1");
        assert_eq!(fmt_f32_cpp(0.0), "0");
        assert_eq!(fmt_f32_cpp(-0.0), "-0");
        assert_eq!(fmt_f32_cpp(0.5), "0.5");
        assert_eq!(fmt_f32_cpp(5.2582283e-05), "5.2582283e-05");
        assert_eq!(fmt_f32_cpp(1234567.0), "1234567");
        assert_eq!(fmt_f32_cpp(1.5e9), "1.5e+09");
        assert_eq!(fmt_f64_cpp(0.470703125), "0.470703125");
    }

    /// `0.470703125` is exactly between `0.47070312` and `0.47070313`.
    /// Ryu (what `std::to_chars` uses) rounds the tie to even; Rust's own
    /// shortest form rounds it up, which made the fvecs gate disagree with the
    /// reference on that one element.
    #[test]
    // The literal is exact (`241 / 512`); clippy compares it with Rust's own
    // shortest form and thinks the extra digits are redundant.
    #[allow(clippy::excessive_precision)]
    fn a_decimal_tie_rounds_like_ryu() {
        assert_eq!(fmt_f32_cpp(0.470703125), "0.47070312");
    }
}

#[cfg(test)]
mod merge_extend_ut {
    use super::*;
    use std::collections::BTreeMap;

    /// A concatenation must not treat "this source's block starts past `until`"
    /// as "this source is exhausted".
    ///
    /// The merged block's `until` is the **smallest** block end among the
    /// sources, so a source whose own block begins after that end returns `0`
    /// postings - it has nothing in *this* block, but plenty in the next ones.
    /// The concatenation used to advance past such a source for good, which is
    /// how a term disappeared from a document's BM25 score: enwiki's
    /// `friedman stroke directorate` scored one document 15.15 at `topn=100`
    /// and 10.92 at `topn=10`.
    ///
    /// Two sealed chunks whose row ranges do not touch is exactly that shape:
    /// chunk 0 spans rows 0..=9, chunk 1 spans 1000..=1009, and the merged first
    /// block ends at row 9 (chunk 0's last row). Chunk 1 must not be dropped.
    #[tokio::test]
    async fn a_source_whose_block_starts_after_until_is_not_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let index_dir = dir.path().to_str().unwrap().to_string();
        let write = |base: u64| {
            let index_dir = index_dir.clone();
            async move {
                let docs: Vec<(u64, u32)> = (base..base + 10).map(|row| (row, 1)).collect();
                let postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::from([(
                    "alpha".to_string(),
                    docs.iter().map(|(row, _)| (*row, 1, vec![0])).collect(),
                )]);
                // A chunk lives in its segment's directory - `seg_{n}` - which
                // is where a seal writes and `load_sealed` looks.
                let dir = storage::invertedindex::format::segment_chunk_dir(&index_dir, base >> 32);
                storage::invertedindex::disk_segment_reader::write_segment_index(
                    &dir,
                    &format!("ft_{base:016x}"),
                    base,
                    &docs,
                    &postings,
                    storage::invertedindex::format::OPTION_FLAG_ALL,
                )
                .await
                .unwrap();
            }
        };
        write(0).await;
        write(1000).await;

        let mut index = TextIndex::new(index_dir.clone(), TextTokenizer::default());
        index.load_sealed().await;
        assert_eq!(index.reader.segments.len(), 2, "both chunks are loaded");

        let (sources, _) = index.term_sources("alpha");
        assert_eq!(sources.len(), 2, "one source per chunk");
        let mut merge = MergeCursor::new(sources, 2, None);
        assert!(merge.concat, "disjoint ascending ranges concatenate");

        // The first merged block ends at row 9: chunk 1 contributes nothing to
        // it, but must stay reachable for the next block.
        let (mut docs, mut tfs, mut lens) = (Vec::new(), Vec::new(), Vec::new());
        merge.extend_block(&mut docs, &mut tfs, &mut lens, 128, 9);
        assert_eq!(docs, (0..10).collect::<Vec<u64>>(), "first block");

        docs.clear();
        tfs.clear();
        lens.clear();
        merge.extend_block(&mut docs, &mut tfs, &mut lens, 128, 1009);
        assert_eq!(
            docs,
            (1000..1010).collect::<Vec<u64>>(),
            "the second chunk's postings must still be reachable"
        );
    }

    /// The block-max WAND over a **sealed** segment must return exactly what the
    /// in-memory path returns, for a query long enough that a skip list has many
    /// items.
    ///
    /// The unit tests in `blockmax_wand_iterator` materialise their lists in
    /// memory, so they never exercise a segment's skip list - and the skip list
    /// is where a block-level optimisation can silently drop documents: a range
    /// is crossed on the strength of its block bounds alone, so a bound that
    /// disagrees with the decoded block prunes a real hit without an error.
    #[tokio::test]
    async fn a_long_query_over_a_sealed_segment_matches_the_in_memory_scan() {
        use crate::invertedindex::search::blockmax_wand_iterator::{
            BlockMaxWandIterator, WandMode,
        };

        const DOCS: u64 = 20000;
        const TERMS: usize = 131;
        let dir = tempfile::tempdir().unwrap();
        let index_dir = dir.path().to_str().unwrap().to_string();

        let mut rng = 0x5eed_1234_abcd_0001u64;
        let mut next = move || {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            rng >> 33
        };
        let docs: Vec<(u64, u32)> = (0..DOCS)
            .map(|row| (row, 20 + (next() % 80) as u32))
            .collect();
        let mut postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::new();
        for t in 0..TERMS {
            let mut list = Vec::new();
            // Wildly uneven densities: a real query mixes terms that hit a
            // third of the table with terms that hit a handful of rows, and the
            // rare ones are what decide where the pivot and the block skip land.
            // A few very long lists (hundreds of blocks) next to very short
            // ones: the long list is what makes the hop repeat, and a repeated
            // hop is where a stale `left` or a wrongly cached block end shows.
            let density = match t % 11 {
                0 => 95,
                1 => 88,
                2 => 60,
                3 => 25,
                4 => 8,
                5 => 2,
                6 => 1,
                7 => 0,
                8 => 45,
                9 => 70,
                _ => 30,
            };
            for (row, len) in &docs {
                if next() % 100 < density {
                    let tf = 1 + (next() % u64::from(*len)) as u32;
                    let pos: Vec<u32> = (0..tf).collect();
                    list.push((*row, tf, pos));
                }
            }
            postings.insert(format!("term{t}"), list);
        }
        // Two chunks over disjoint, ascending row ranges, so every term's
        // sources concatenate (`MergeCursor::concat`) instead of a single
        // pass-through - the shape a table reaches after one seal and a second
        // import, and the one `skip_block_shallow` reaches through `next`.
        let (lo, mid) = docs.split_at((DOCS / 2) as usize);
        let mut lo_postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::new();
        let mut hi_postings: BTreeMap<String, Vec<(u64, u32, Vec<u32>)>> = BTreeMap::new();
        for t in 0..TERMS {
            let name = format!("term{t}");
            let (low, high): (Vec<_>, Vec<_>) = postings[&name]
                .iter()
                .cloned()
                .partition(|(row, _, _)| *row < DOCS / 2);
            lo_postings.insert(name.clone(), low);
            hi_postings.insert(name, high);
        }
        for (base, part_docs, part_postings) in
            [(0u64, lo, lo_postings), (DOCS / 2, mid, hi_postings)]
        {
            let dir_seg = storage::invertedindex::format::segment_chunk_dir(&index_dir, base >> 32);
            storage::invertedindex::disk_segment_reader::write_segment_index(
                &dir_seg,
                &format!("ft_{base:016x}"),
                base,
                part_docs,
                &part_postings,
                storage::invertedindex::format::OPTION_FLAG_ALL,
            )
            .await
            .unwrap();
        }

        let mut index = TextIndex::new(index_dir.clone(), TextTokenizer::default());
        index.load_sealed().await;
        assert_eq!(index.reader.segments.len(), 2, "both chunks are loaded");

        // A memory tail above the sealed chunks: the shape a live table always
        // has, and the one where the merge is neither a pass-through nor a
        // concatenation. Every term appears in every tail row, so each query
        // reaches the k-way path.
        const TAIL: u64 = 300;
        let tokenizer = TextTokenizer::default();
        for row in DOCS..DOCS + TAIL {
            let mut text = String::new();
            for t in 0..TERMS {
                text.push_str(&format!("term{t} "));
            }
            assert!(index.mem.insert(row, &text, &tokenizer, usize::MAX));
        }

        for t in 0..TERMS {
            let (sources, _) = index.term_sources(&format!("term{t}"));
            let sealed_df: usize = sources.iter().map(|s| s.df()).sum();
            let written = postings[&format!("term{t}")].len() + TAIL as usize;
            assert_eq!(
                sealed_df, written,
                "term{t}: the index holds {sealed_df} postings, the writer was given {written}"
            );
        }
        let mut all_docs: Vec<(u64, u32)> = docs.clone();
        all_docs.extend((DOCS..DOCS + TAIL).map(|row| (row, 131)));
        let total_len: u64 = all_docs.iter().map(|(_, l)| u64::from(*l)).sum();
        let owned_flats: Vec<Vec<(u64, u32, u32)>> = (0..TERMS)
            .map(|t| {
                let mut list: Vec<(u64, u32, u32)> = postings[&format!("term{t}")]
                    .iter()
                    .map(|(row, tf, _)| (*row, *tf, all_docs[*row as usize].1))
                    .collect();
                // The tail hits every term once per row.
                list.extend((DOCS..DOCS + TAIL).map(|row| (row, 1, 131)));
                list
            })
            .collect();
        let dead = common::RowBitmap::new();
        for k in [1usize, 3, 10, 25, 50, 100] {
            let sealed_units: Vec<crate::WandUnit<'_>> = (0..TERMS)
                .map(|t| {
                    let (sources, from) = index.term_sources(&format!("term{t}"));
                    assert!(!sources.is_empty(), "term{t} has a sealed source");
                    let merge = MergeCursor::new(sources, from, None);
                    crate::WandUnit {
                        stream: crate::WandStream::Term(crate::TermStream::new(merge)),
                        weight: 1.0,
                        idf: 1.0,
                        delta: None,
                    }
                })
                .collect();
            let sealed = BlockMaxWandIterator::new(
                vec![crate::WandField {
                    n_docs: (DOCS + TAIL) as usize,
                    total_len,
                    units: sealed_units,
                }],
                k,
                &dead,
                0.0,
                1,
                WandMode::Bm25,
            )
            .run();

            let mem_units: Vec<crate::WandUnit<'_>> = owned_flats
                .iter()
                .map(|list| crate::WandUnit {
                    stream: crate::WandStream::Term(crate::TermStream::from_owned(list.clone())),
                    weight: 1.0,
                    idf: 1.0,
                    delta: None,
                })
                .collect();
            let in_memory = BlockMaxWandIterator::new(
                vec![crate::WandField {
                    n_docs: (DOCS + TAIL) as usize,
                    total_len,
                    units: mem_units,
                }],
                k,
                &dead,
                0.0,
                1,
                WandMode::Bm25,
            )
            .run();

            let ids = |r: &[(u64, f64)]| r.iter().map(|(d, _)| *d).collect::<Vec<u64>>();
            eprintln!("k={k} sealed={:?}", sealed);
            eprintln!("k={k} memory={:?}", in_memory);
            assert_eq!(
                ids(&sealed),
                ids(&in_memory),
                "k={k}: the sealed segment's block skip dropped or added a document"
            );
        }
    }
}

#[cfg(test)]
mod tla_row_range_tests {
    use super::RowRange;

    /// The TLA+ `RowAllocator` model uses `seg * 8 + offset` to keep TLC
    /// arithmetic small. This test covers the real `segment << 32 | offset`
    /// packing and the seam in `RowRange::seq_at` on the native representation.
    #[test]
    fn seq_at_uses_high_32_bit_segment_stride() {
        let cap = 4usize;
        let first = (1usize << 32) | 2usize;
        let second = 2usize << 32;
        let range = RowRange {
            base: first,
            append: 5,
            ranges: [(first, 2), (second, 2)],
            range_count: 2,
        };

        assert_eq!(range.seq_at(0), first);
        assert_eq!(range.seq_at(1), first + 1);
        assert_eq!(range.seq_at(2), second);
        assert_eq!(range.seq_at(3), second + 1);
        assert_eq!(range.seq_at(2) - range.seq_at(1), (1usize << 32) - 3);

        for seg in 1..=4usize {
            for off in 0..cap {
                let id = (seg << 32) | off;
                assert_eq!(id >> 32, seg);
                assert_eq!(id & 0xffff_ffff, off);
            }
        }
    }
}
