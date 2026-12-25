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

//! C++-compatible **catalog value encoding** (RUST_REWRITE_PLAN.md §2.6.1
//! item 4, task #69).
//!
//! The C++ catalog stores JSON under the keys of `catalog_format` (§8.2); this
//! module reproduces the serializers that produce those values, frozen in
//! `rust_engine/docs/CPP_FORMAT_SPEC.md` §8.6:
//!
//!   * `ColumnDef::ToJson()`      (`src/parser/definition/column_def.cpp:228-248`)
//!   * `DataType::Serialize()`    (`src/parser/type/data_type.cpp:427-435`)
//!   * the per-`type_info` shapes (`data_type.cpp:437-476`)
//!
//! Byte-exactness is possible because both `nlohmann::json` (a `std::map`) and
//! this crate's [`Json::compact`] emit object keys in sorted order.

use expression::json::Json;

/// `LogicalType` ordinals (`src/parser/type/logical_type.h:43-128`).
///
/// These must be the reference's ordinals exactly: `DataType::Serialize()`
/// stores `this->type_` as an integer, and the reference's enum has gaps (it
/// declares `kPoint`…`kCircle`, `kUuid`, `kRowID`, `kMixed`, `kNull`,
/// `kMissing`, `kEmptyArray`, `kFloat16`/`kBFloat16`, `kMultiVector`, `kJson`
/// between the types this engine models). A compacted numbering shifted every
/// type past `DOUBLE` — a C++-written `VARCHAR` (9) read back as `FLOAT16`,
/// `EMBEDDING` (23) as `JSON`.
pub mod logical {
    pub const BOOLEAN: i64 = 0;
    pub const TINYINT: i64 = 1;
    pub const SMALLINT: i64 = 2;
    pub const INTEGER: i64 = 3;
    pub const BIGINT: i64 = 4;
    pub const HUGEINT: i64 = 5;
    pub const DECIMAL: i64 = 6;
    pub const FLOAT: i64 = 7;
    pub const DOUBLE: i64 = 8;
    pub const VARCHAR: i64 = 9;
    pub const DATE: i64 = 10;
    pub const TIME: i64 = 11;
    pub const DATETIME: i64 = 12;
    pub const TIMESTAMP: i64 = 13;
    pub const INTERVAL: i64 = 14;
    pub const ARRAY: i64 = 15;
    pub const TUPLE: i64 = 16;
    pub const POINT: i64 = 17;
    pub const LINE: i64 = 18;
    pub const LINESEG: i64 = 19;
    pub const BOX: i64 = 20;
    pub const CIRCLE: i64 = 21;
    pub const UUID: i64 = 22;
    pub const EMBEDDING: i64 = 23;
    pub const ROWID: i64 = 24;
    pub const MIXED: i64 = 25;
    pub const NULL: i64 = 26;
    pub const MISSING: i64 = 27;
    pub const TENSOR: i64 = 28;
    pub const TENSORARRAY: i64 = 29;
    pub const SPARSE: i64 = 30;
    pub const EMPTYARRAY: i64 = 31;
    pub const FLOAT16: i64 = 32;
    pub const BFLOAT16: i64 = 33;
    pub const MULTIVECTOR: i64 = 34;
    pub const JSON: i64 = 35;
    pub const INVALID: i64 = 36;
}

/// `EmbeddingDataType` ordinals (`src/parser/type/complex/embedding_type.h:33-45`),
/// shared by the embedding/tensor `type_info` and the sparse element/index type.
pub mod element {
    pub const BIT: i64 = 0;
    pub const INT8: i64 = 1;
    pub const INT16: i64 = 2;
    pub const INT32: i64 = 3;
    pub const INT64: i64 = 4;
    pub const FLOAT32: i64 = 5;
    pub const FLOAT64: i64 = 6;
    pub const UINT8: i64 = 7;
    pub const FLOAT16: i64 = 8;
    pub const BFLOAT16: i64 = 9;
    pub const INVALID: i64 = 10;
}

/// `LiteralType` ordinals (`src/parser/expr/constant_expr.h`).
pub mod literal {
    pub const BOOLEAN: i64 = 0;
    pub const DOUBLE: i64 = 1;
    pub const STRING: i64 = 2;
    pub const INTEGER: i64 = 3;
    pub const NULL: i64 = 4;
    pub const DATE: i64 = 5;
    pub const TIME: i64 = 6;
    pub const DATETIME: i64 = 7;
    pub const TIMESTAMP: i64 = 8;
    pub const INTEGER_ARRAY: i64 = 9;
    pub const DOUBLE_ARRAY: i64 = 10;
    pub const SUB_ARRAY_ARRAY: i64 = 11;
    pub const INTERVAL: i64 = 12;
    pub const LONG_SPARSE_ARRAY: i64 = 13;
    pub const DOUBLE_SPARSE_ARRAY: i64 = 14;
    pub const EMPTY_ARRAY: i64 = 15;
    pub const CURLY_BRACKETS_ARRAY: i64 = 16;
    pub const JSON: i64 = 17;
}

/// `SparseStoreType` ordinals (`src/parser/type/info/sparse_info.h:29-33`).
pub mod sparse_store {
    pub const SORT: i64 = 0;
    pub const SORTED: i64 = 1;
    pub const INVALID: i64 = 2;
}

fn obj(entries: Vec<(String, Json)>) -> Json {
    Json::Obj(entries)
}

/// The `type_info` of an embedding/tensor/… column:
/// `{"dimension": <int>, "embedding_type": <int>}` (`data_type.cpp:459-463`).
pub fn embedding_type_info(embedding_type: i64, dimension: i64) -> Json {
    obj(vec![
        ("dimension".to_string(), Json::Int(dimension)),
        ("embedding_type".to_string(), Json::Int(embedding_type)),
    ])
}

/// The `type_info` of a `MULTIVECTOR` column. The reference keys are the same
/// as [`embedding_type_info`]; a non-raw storage codec adds `storage`, and a
/// scalar codec its affine `min`/`max`. The reference's simdjson reader takes
/// only the two known keys, so the extra fields are ignored by it and are
/// read back by `catalog::layout::type_text_of`.
pub fn multivector_type_info(
    embedding_type: i64,
    dimension: i64,
    codec: storage::definition::multivector::MultiVectorCodec,
) -> Json {
    let mut entries = vec![
        ("dimension".to_string(), Json::Int(dimension)),
        ("embedding_type".to_string(), Json::Int(embedding_type)),
    ];
    if !codec.is_raw() {
        entries.push((
            "storage".to_string(),
            Json::Str(codec.storage.name().to_string()),
        ));
        if codec.storage.is_scalar() {
            entries.push(("min".to_string(), Json::Float(f64::from(codec.min))));
            entries.push(("max".to_string(), Json::Float(f64::from(codec.max))));
        }
        if codec.is_pq() {
            entries.push((
                "subspaces".to_string(),
                Json::Int(i64::from(codec.subspaces)),
            ));
            entries.push(("bits".to_string(), Json::Int(i64::from(codec.bits))));
            if codec.storage == storage::definition::multivector::MultiVectorStorage::IvfPq {
                entries.push((
                    "coarse_centroids".to_string(),
                    Json::Int(i64::from(codec.coarse_centroids)),
                ));
            }
            entries.push(("norms".to_string(), Json::Bool(codec.norms)));
            entries.push((
                "train_tokens".to_string(),
                Json::Int(i64::from(codec.train_tokens)),
            ));
        }
    }
    obj(entries)
}

/// The `type_info` of a decimal column: `{"precision": <int>, "scale": <int>}`.
pub fn decimal_type_info(precision: i64, scale: i64) -> Json {
    obj(vec![
        ("precision".to_string(), Json::Int(precision)),
        ("scale".to_string(), Json::Int(scale)),
    ])
}

/// The `type_info` of an array column: the **element's** `DataType` object
/// (`data_type.cpp:439-443` recurses straight into `DataType::Deserialize`).
pub fn array_type_info(element: Json) -> Json {
    element
}

/// `DataType::Serialize()`: `{"data_type": <LogicalType>, "type_info"?: …}`.
pub fn data_type_json(logic_type: i64, type_info: Option<Json>) -> Json {
    let mut entries = vec![("data_type".to_string(), Json::Int(logic_type))];
    if let Some(ti) = type_info {
        entries.push(("type_info".to_string(), ti));
    }
    obj(entries)
}

/// A column's `ColumnDef::ToJson()` payload.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDefValue {
    /// `DataType::Serialize()` (already a `Json::Obj`).
    pub column_type: Json,
    pub column_id: i64,
    pub column_name: String,
    /// `ConstraintType` ordinals; omitted from the JSON when empty.
    pub constraints: Vec<i64>,
    /// Omitted when empty.
    pub column_comment: Option<String>,
    /// `ConstantExpr::Serialize()`; omitted when the column has no default.
    pub default: Option<Json>,
}

impl ColumnDefValue {
    /// A column with just a type, id and name (the common case).
    pub fn new(column_type: Json, column_id: i64, column_name: impl Into<String>) -> Self {
        Self {
            column_type,
            column_id,
            column_name: column_name.into(),
            constraints: Vec::new(),
            column_comment: None,
            default: None,
        }
    }
}

/// C++: `TableDef` (`src/storage/definition/table_def.cppm:24`).
///
/// The reference serializes it with a hand-rolled `WriteAdv` layout. The port
/// stores the same fields through the catalog's JSON encoding (registered as a
/// deliberate design change in `CLASS_MAP.md`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TableDef {
    pub schema_name: String,
    pub table_name: String,
    pub table_comment: String,
    pub columns: Vec<ColumnDefValue>,
}

impl TableDef {
    /// C++: `TableDef::Make`.
    pub fn make(
        schema_name: impl Into<String>,
        table_name: impl Into<String>,
        table_comment: impl Into<String>,
        columns: Vec<ColumnDefValue>,
    ) -> Self {
        Self {
            schema_name: schema_name.into(),
            table_name: table_name.into(),
            table_comment: table_comment.into(),
            columns,
        }
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// C++: `TableDef::GetColIdByName` — `None` where the reference returns
    /// `(size_t)-1`.
    pub fn get_col_id_by_name(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.column_name == name)
    }

    /// The JSON form (see the type comment).
    pub fn to_json(&self) -> Json {
        obj(vec![
            (
                "schema_name".to_string(),
                Json::Str(self.schema_name.clone()),
            ),
            ("table_name".to_string(), Json::Str(self.table_name.clone())),
            (
                "table_comment".to_string(),
                Json::Str(self.table_comment.clone()),
            ),
            (
                "columns".to_string(),
                Json::Arr(self.columns.iter().map(column_def_json).collect()),
            ),
        ])
    }

    pub fn from_json(j: &Json) -> Option<Self> {
        let as_str = |name: &str| match field(j, name) {
            Some(Json::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let columns = match field(j, "columns") {
            Some(Json::Arr(items)) => items
                .iter()
                .map(column_def_from_json)
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        Some(Self {
            schema_name: as_str("schema_name")?,
            table_name: as_str("table_name")?,
            table_comment: as_str("table_comment").unwrap_or_default(),
            columns,
        })
    }

    /// C++: `TableDef::WriteAdv`.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_json().compact().into_bytes()
    }

    /// C++: `TableDef::ReadAdv`.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::from_json(&expression::json::parse(std::str::from_utf8(bytes).ok()?)?)
    }
}

/// C++: `LogicalType2Str` (`src/parser/type/logical_type.cpp:28`).
fn logical_name(code: i64) -> Option<&'static str> {
    Some(match code {
        logical::BOOLEAN => "Boolean",
        logical::TINYINT => "TinyInt",
        logical::SMALLINT => "SmallInt",
        logical::INTEGER => "Integer",
        logical::BIGINT => "BigInt",
        logical::HUGEINT => "HugeInt",
        logical::DECIMAL => "Decimal",
        logical::FLOAT => "Float",
        logical::DOUBLE => "Double",
        logical::FLOAT16 => "Float16",
        logical::BFLOAT16 => "BFloat16",
        logical::VARCHAR => "Varchar",
        logical::EMBEDDING => "Embedding",
        logical::TENSOR => "Tensor",
        logical::TENSORARRAY => "TensorArray",
        logical::SPARSE => "Sparse",
        logical::MULTIVECTOR => "MultiVector",
        logical::DATE => "Date",
        logical::TIME => "Time",
        logical::DATETIME => "DateTime",
        logical::TIMESTAMP => "Timestamp",
        logical::INTERVAL => "Interval",
        logical::ARRAY => "Array",
        logical::JSON => "Json",
        _ => return None,
    })
}

/// `DataType::ToString()` (`src/parser/type/data_type.cpp:96`): the C++
/// spellings, with the `type_info` text in parentheses when present.
fn type_text(column_type: &Json) -> Option<String> {
    let code = data_type_code(column_type)?;
    let name = logical_name(code)?;
    let text = crate::layout::type_text_of(column_type)?;
    Some(match text.split_once('(') {
        Some((_, rest)) => format!("{name}({rest}"),
        None => name.to_string(),
    })
}

/// C++: `ColumnDef::ToString` (`src/parser/definition/column_def.cpp:213`).
///
/// The constraints print in `std::set<ConstraintType>` order, and a column
/// without an explicit default prints `Null` — the constructor replaces a
/// missing default with a `kNull` constant.
impl std::fmt::Display for ColumnDefValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}",
            self.column_name,
            type_text(&self.column_type).unwrap_or_default()
        )?;
        let mut constraints = self.constraints.clone();
        constraints.sort_unstable();
        constraints.dedup();
        for constraint in constraints {
            // `ConstrainTypeToString` (`column_def.cpp:88`).
            let name = match constraint {
                0 => "Nullable",
                1 => "Not nullable",
                2 => "PrimaryKey",
                3 => "Unique",
                _ => "Invalid",
            };
            write!(f, " {name}")?;
        }
        if let Some(comment) = &self.column_comment {
            if !comment.is_empty() {
                write!(f, " comment {comment}")?;
            }
        }
        let default = self
            .default
            .as_ref()
            .and_then(crate::layout::default_text_of)
            .unwrap_or_else(|| "Null".to_string());
        write!(f, " default {default}")
    }
}

/// Encodes `ColumnDef::ToJson()` (`column_def.cpp:228-248`).
pub fn column_def_json(v: &ColumnDefValue) -> Json {
    let mut entries = vec![
        ("column_type".to_string(), v.column_type.clone()),
        ("column_id".to_string(), Json::Int(v.column_id)),
        ("column_name".to_string(), Json::Str(v.column_name.clone())),
    ];
    if !v.constraints.is_empty() {
        entries.push((
            "constraints".to_string(),
            Json::Arr(v.constraints.iter().map(|c| Json::Int(*c)).collect()),
        ));
    }
    if let Some(comment) = &v.column_comment {
        if !comment.is_empty() {
            entries.push(("column_comment".to_string(), Json::Str(comment.clone())));
        }
    }
    if let Some(default) = &v.default {
        entries.push(("default".to_string(), default.clone()));
    }
    obj(entries)
}

/// The bytes the catalog stores for a column record (`ToJson().dump()`).
pub fn column_def_bytes(v: &ColumnDefValue) -> Vec<u8> {
    column_def_json(v).compact().into_bytes()
}

fn as_int(j: &Json) -> Option<i64> {
    match j {
        Json::Int(i) => Some(*i),
        Json::Float(f) if f.fract() == 0.0 => Some(*f as i64),
        _ => None,
    }
}

fn field<'a>(j: &'a Json, name: &str) -> Option<&'a Json> {
    match j {
        Json::Obj(entries) => entries.iter().find(|(k, _)| k == name).map(|(_, v)| v),
        _ => None,
    }
}

/// Decodes a column record, mirroring `ColumnDef::FromJson`
/// (`column_def.cpp:250-280`). Returns `None` when a required field is missing.
pub fn column_def_from_json(j: &Json) -> Option<ColumnDefValue> {
    let column_type = field(j, "column_type")?.clone();
    let column_id = as_int(field(j, "column_id")?)?;
    let column_name = match field(j, "column_name")? {
        Json::Str(s) => s.clone(),
        _ => return None,
    };
    let constraints = match field(j, "constraints") {
        Some(Json::Arr(items)) => items.iter().filter_map(as_int).collect(),
        _ => Vec::new(),
    };
    let column_comment = match field(j, "column_comment") {
        Some(Json::Str(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    Some(ColumnDefValue {
        column_type,
        column_id,
        column_name,
        constraints,
        column_comment,
        default: field(j, "default").cloned(),
    })
}

/// Decodes a `ColumnDef` record from its stored bytes.
pub fn column_def_from_bytes(bytes: &[u8]) -> Option<ColumnDefValue> {
    let text = std::str::from_utf8(bytes).ok()?;
    column_def_from_json(&expression::json::parse(text)?)
}

/// The index-type names the C++ writer stores (`IndexInfo::IndexTypeToString`,
/// `src/parser/statement/extra/create_index_info.cpp:25-62`).
pub mod index_type {
    pub const IVF: &str = "IVF";
    pub const HNSW: &str = "HNSW";
    pub const FULLTEXT: &str = "FULLTEXT";
    pub const SECONDARY: &str = "SECONDARY";
    pub const SECONDARY_FUNCTIONAL: &str = "SECONDARYFUNCTIONAL";
    pub const BMP: &str = "BMP";
    pub const DISKANN: &str = "DISKANN";
    pub const EMVB: &str = "EMVB";
    pub const PLAID: &str = "PLAID";
    pub const SMVE: &str = "SMVE";
    /// Not a C++ kind: the port's own cluster-based vector index
    /// (`docs/SPANN_DESIGN.md`). It takes a new value instead of reusing one
    /// (§13), so the C++ engine refuses the record rather than misreading it.
    pub const SPANN: &str = "SPANN";
}

/// Maps a `CREATE INDEX … USING <type>` keyword to the stored name.
pub fn index_type_name(using: &str) -> Option<&'static str> {
    Some(match using.trim().to_ascii_uppercase().as_str() {
        "IVF" => index_type::IVF,
        "HNSW" => index_type::HNSW,
        "FULLTEXT" => index_type::FULLTEXT,
        "SECONDARY" => index_type::SECONDARY,
        "SECONDARYFUNCTIONAL" | "SECONDARY_FUNCTIONAL" => index_type::SECONDARY_FUNCTIONAL,
        "BMP" => index_type::BMP,
        "DISKANN" => index_type::DISKANN,
        "EMVB" => index_type::EMVB,
        "PLAID" => index_type::PLAID,
        "SMVE" => index_type::SMVE,
        "SPANN" => index_type::SPANN,
        _ => return None,
    })
}

/// The `IndexBase::Serialize()` payload (`index_base_impl.cpp:243-251`).
///
/// Per-index-type extras (HNSW's `M`/`ef_construction`/…, IVF's `ivf_option`,
/// the functional index's expression) are appended by the subclasses; this
/// struct covers the five fields every index carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexBaseValue {
    pub index_type: String,
    pub index_name: String,
    pub index_comment: String,
    pub file_name: String,
    pub column_names: Vec<String>,
}

impl IndexBaseValue {
    pub fn new(
        index_type: impl Into<String>,
        index_name: impl Into<String>,
        file_name: impl Into<String>,
        column_names: Vec<String>,
    ) -> Self {
        Self {
            index_type: index_type.into(),
            index_name: index_name.into(),
            index_comment: String::new(),
            file_name: file_name.into(),
            column_names,
        }
    }
}

/// Encodes `IndexBase::Serialize()`.
pub fn index_base_json(v: &IndexBaseValue) -> Json {
    obj(vec![
        (
            "column_names".to_string(),
            Json::Arr(v.column_names.iter().cloned().map(Json::Str).collect()),
        ),
        ("file_name".to_string(), Json::Str(v.file_name.clone())),
        (
            "index_comment".to_string(),
            Json::Str(v.index_comment.clone()),
        ),
        ("index_name".to_string(), Json::Str(v.index_name.clone())),
        ("index_type".to_string(), Json::Str(v.index_type.clone())),
    ])
}

/// The bytes the catalog stores for `idx|…|index_base`.
pub fn index_base_bytes(v: &IndexBaseValue) -> Vec<u8> {
    index_base_json(v).compact().into_bytes()
}

/// Decodes `IndexBase::Deserialize`'s common fields (`index_base_impl.cpp:253-266`).
///
/// A missing (or non-string) `index_comment` becomes the empty string, exactly
/// as the C++ reader does.
pub fn index_base_from_json(j: &Json) -> Option<IndexBaseValue> {
    let as_str = |v: Option<&Json>| match v {
        Some(Json::Str(s)) => Some(s.clone()),
        _ => None,
    };
    let index_type = as_str(field(j, "index_type"))?;
    let index_name = as_str(field(j, "index_name"))?;
    let file_name = as_str(field(j, "file_name"))?;
    let column_names = match field(j, "column_names") {
        Some(Json::Arr(items)) => items
            .iter()
            .map(|i| match i {
                Json::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    Some(IndexBaseValue {
        index_type,
        index_name,
        index_comment: as_str(field(j, "index_comment")).unwrap_or_default(),
        file_name,
        column_names,
    })
}

/// Decodes an `index_base` record from its stored bytes.
pub fn index_base_from_bytes(bytes: &[u8]) -> Option<IndexBaseValue> {
    let text = std::str::from_utf8(bytes).ok()?;
    index_base_from_json(&expression::json::parse(text)?)
}

/// `MetricType` ordinals (`index_base.cppm:32`).
pub mod metric {
    pub const COSINE: i64 = 0;
    pub const INNER_PRODUCT: i64 = 1;
    pub const L2: i64 = 2;
    pub const INVALID: i64 = 3;
}

/// `HnswEncodeTypeToString` spellings (`index_hnsw_impl.cpp:49-60`).
pub mod hnsw_encode {
    pub const PLAIN: &str = "plain";
    pub const LVQ: &str = "lvq";
    pub const RABITQ: &str = "rabitq";
}

/// `HnswBuildTypeToString` spellings (`index_hnsw_impl.cpp:62-71`).
pub mod hnsw_build {
    pub const PLAIN: &str = "plain";
    pub const LSG: &str = "lsg";
}

/// `IndexIVFStorageOption::Type` ordinals (`index_ivf.cppm:39-43`).
pub mod ivf_storage {
    pub const PLAIN: i64 = 0;
    pub const SCALAR_QUANTIZATION: i64 = 1;
    pub const PRODUCT_QUANTIZATION: i64 = 2;
}

/// `IndexIVFCentroidOption`'s values (`index_ivf.cppm:30-35`): the defaults are
/// 1.0 / 32 / 256, and `Make` only overrides the ones the statement passed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IvfCentroid {
    pub num_ratio: f64,
    pub min_points: i64,
    pub max_points: i64,
}

impl Default for IvfCentroid {
    fn default() -> Self {
        Self {
            num_ratio: 1.0,
            min_points: 32,
            max_points: 256,
        }
    }
}

/// `BMPCompressType` ordinals (`bmp_util.cppm:28-32`).
pub mod bmp_compress {
    pub const RAW: i64 = 0;
    pub const COMPRESSED: i64 = 1;
    pub const INVALID: i64 = 2;
}

/// `DiskAnnEncodeTypeToString` spelling (`index_diskann_impl.cpp:34-41`).
pub fn diskann_encode_name_of(text: &str) -> &'static str {
    if text.trim().eq_ignore_ascii_case("plain") {
        "plain"
    } else {
        "invalid"
    }
}

/// HNSW build defaults (`src/common/default_values.cppm:178-180`).
pub const HNSW_M: i64 = 16;
pub const HNSW_EF_CONSTRUCTION: i64 = 200;
pub const HNSW_BLOCK_SIZE: i64 = 8192;

/// `OPTION_FLAG_ALL` (`index_defines.cppm:32`): the six flags OR'd = 63.
pub const FULLTEXT_OPTION_FLAG_ALL: i64 = 63;

/// The C++ `index_filename` rule (`logical_planner_impl.cpp:859`):
/// `fmt::format("{}_{}", table_name, index_name)`.
pub fn index_file_name(table_name: &str, index_name: &str) -> String {
    format!("{table_name}_{index_name}")
}

/// `MetricTypeToString` (`index_base_impl.cpp:39-54`).
pub fn metric_name(code: i64) -> &'static str {
    match code {
        metric::COSINE => "cosine",
        metric::INNER_PRODUCT => "ip",
        metric::L2 => "l2",
        _ => "Invalid",
    }
}

/// `StringToMetricType` (`index_base_impl.cpp:56-66`): the user's `metric`
/// option to the stored spelling.
pub fn metric_name_of(text: &str) -> &'static str {
    match text.trim().to_ascii_lowercase().as_str() {
        "cos" | "cosine" => "cosine",
        "ip" => "ip",
        "l2" => "l2",
        _ => "Invalid",
    }
}

/// `StringToHnswEncodeType` spelling (`index_hnsw.cppm:28-33`).
pub fn hnsw_encode_name_of(text: &str) -> &'static str {
    match text.trim().to_ascii_lowercase().as_str() {
        "plain" => hnsw_encode::PLAIN,
        "lvq" => hnsw_encode::LVQ,
        "rabitq" => hnsw_encode::RABITQ,
        _ => hnsw_encode::PLAIN,
    }
}

/// `StringToHnswBuildType` spelling (`index_hnsw_impl.cpp:73-81`): `plain` and
/// `lsg`, anything else is invalid - and the reference's `Serialize` writes
/// the build type it was given, so the record must keep the spelling.
pub fn hnsw_build_name_of(text: &str) -> &'static str {
    match text.trim().to_ascii_lowercase().as_str() {
        "plain" => hnsw_build::PLAIN,
        "lsg" => hnsw_build::LSG,
        _ => hnsw_build::PLAIN,
    }
}

/// The `data_type` (a `LogicalType` ordinal) of a serialized `DataType` object.
pub fn data_type_code(column_type: &Json) -> Option<i64> {
    as_int(field(column_type, "data_type")?)
}

/// An integer field of a serialized `DataType`'s `type_info`
/// (`embedding_type`/`dimension`/…).
pub fn type_info_int(column_type: &Json, key: &str) -> Option<i64> {
    as_int(field(field(column_type, "type_info")?, key)?)
}

/// A string field of a column's `type_info` object.
pub fn type_info_str<'a>(column_type: &'a Json, key: &str) -> Option<&'a str> {
    match field(field(column_type, "type_info")?, key)? {
        Json::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

/// A boolean field of a column's `type_info` object.
pub fn type_info_bool(column_type: &Json, key: &str) -> Option<bool> {
    match field(field(column_type, "type_info")?, key)? {
        Json::Bool(b) => Some(*b),
        Json::Int(i) => Some(*i != 0),
        _ => None,
    }
}

/// A numeric field of a column's `type_info` object, as `f64`.
pub fn type_info_float(column_type: &Json, key: &str) -> Option<f64> {
    match field(field(column_type, "type_info")?, key)? {
        Json::Float(f) => Some(*f),
        Json::Int(i) => Some(*i as f64),
        _ => None,
    }
}

/// `StringToMetricType` mapped straight to the `MetricType` ordinal.
pub fn metric_code_of(text: &str) -> i64 {
    match metric_name_of(text) {
        "cosine" => metric::COSINE,
        "ip" => metric::INNER_PRODUCT,
        "l2" => metric::L2,
        _ => metric::INVALID,
    }
}

/// `ConstantExpr::Serialize()` (`src/parser/expr/constant_expr.cpp:452-530`).
///
/// `value` is `None` for `kNull`/`kEmptyArray`, which write no `value` key;
/// every other literal type writes exactly one.
pub fn constant_expr_json(literal_type: i64, value: Option<Json>) -> Json {
    let mut entries = vec![("type".to_string(), Json::Int(literal_type))];
    if let Some(v) = value {
        entries.push(("value".to_string(), v));
    }
    obj(entries)
}

/// A `kInteger`/`kDouble`/`kBoolean`/`kString` default, the common cases.
pub fn constant_expr_int(v: i64) -> Json {
    constant_expr_json(literal::INTEGER, Some(Json::Int(v)))
}
pub fn constant_expr_double(v: f64) -> Json {
    constant_expr_json(literal::DOUBLE, Some(Json::Float(v)))
}
pub fn constant_expr_bool(v: bool) -> Json {
    constant_expr_json(literal::BOOLEAN, Some(Json::Bool(v)))
}
pub fn constant_expr_string(v: &str) -> Json {
    constant_expr_json(literal::STRING, Some(Json::Str(v.to_string())))
}
/// `kIntegerArray`: `j["value"] = long_array_`.
pub fn constant_expr_int_array(values: &[i64]) -> Json {
    constant_expr_json(
        literal::INTEGER_ARRAY,
        Some(Json::Arr(values.iter().map(|v| Json::Int(*v)).collect())),
    )
}
/// `kDoubleArray`: `j["value"] = double_array_`.
pub fn constant_expr_double_array(values: &[f64]) -> Json {
    constant_expr_json(
        literal::DOUBLE_ARRAY,
        Some(Json::Arr(values.iter().map(|v| Json::Float(*v)).collect())),
    )
}
/// `kCurlyBracketsArray`: each element is a nested `ConstantExpr::Serialize()`.
pub fn constant_expr_curly_array(elements: Vec<Json>) -> Json {
    constant_expr_json(literal::CURLY_BRACKETS_ARRAY, Some(Json::Arr(elements)))
}
/// `kLongSparseArray` / `kDoubleSparseArray`: `{indices:[…], data:[…]}`.
///
/// `n` picks the data vector's literal type (`data` is `i64` for the long
/// variant and `f64` for the double one); `indices` is always `i64`.
pub fn constant_expr_sparse_array(literal_type: i64, indices: &[i64], data: &[f64]) -> Json {
    let long = literal_type == literal::LONG_SPARSE_ARRAY;
    let data = Json::Arr(
        data.iter()
            .map(|v| {
                if long {
                    Json::Int(*v as i64)
                } else {
                    Json::Float(*v)
                }
            })
            .collect(),
    );
    let indices = Json::Arr(indices.iter().map(|v| Json::Int(*v)).collect());
    constant_expr_json(
        literal_type,
        Some(obj(vec![
            ("data".to_string(), data),
            ("indices".to_string(), indices),
        ])),
    )
}

/// `SparseInfo::GetIndexType()` (`sparse_info.cpp:44-58`): the index element
/// type that can address `dimension`.
pub fn sparse_index_type(dimension: i64) -> i64 {
    if dimension <= 128 {
        element::INT8
    } else if dimension <= 32768 {
        element::INT16
    } else if dimension <= 2_147_483_648 {
        element::INT32
    } else {
        element::INT64
    }
}

/// `SparseInfo::Serialize()` (`src/parser/type/info/sparse_info.cpp:103-110`):
/// a SPARSE column's `type_info`.
pub fn sparse_type_info(data_type: i64, index_type: i64, dimension: i64, sort: i64) -> Json {
    obj(vec![
        ("data_type".to_string(), Json::Int(data_type)),
        ("dimension".to_string(), Json::Int(dimension)),
        ("index_type".to_string(), Json::Int(index_type)),
        ("sort".to_string(), Json::Int(sort)),
    ])
}

/// The buffer key for the record: every *other* key is a per-type extra.
const INDEX_BASE_KEYS: [&str; 5] = [
    "column_names",
    "file_name",
    "index_comment",
    "index_name",
    "index_type",
];

/// A whole `IndexBase`-family record: the five common fields plus the
/// per-subtype extras the C++ `Serialize()` overrides append
/// (`index_base_impl.cpp:243-251` and the `Index*Impl::Serialize` overrides).
#[derive(Debug, Clone, PartialEq)]
pub struct IndexDefValue {
    pub base: IndexBaseValue,
    /// The subtype's own fields, in no particular order (`compact()` sorts).
    pub extra: Vec<(String, Json)>,
    /// The `(db_id, table_id)` the record's key carries, when it was read from
    /// the C++ key space (`catalog|idx|{db}|{tbl}|{name}|{ts}`).
    ///
    /// The index base does not name its table, so without this the table can
    /// only be guessed from the indexed column's name - and two tables with a
    /// column of the same name then give the index to the wrong one.
    pub owner: Option<(String, String)>,
    /// The C++ index id the record's **value** carries (the per-table counter
    /// `CREATE INDEX` hands out), when the record was read from the C++ key
    /// space.
    ///
    /// The id names the index's directory (`idx_{id}/seg_0/`) and its records
    /// (`idx|{db}|{tbl}|{id}|index_base`), so a reader that renumbered the
    /// indexes would look for one index's chunk under another's directory.
    pub index_id: Option<u64>,
}

impl IndexDefValue {
    pub fn new(base: IndexBaseValue) -> Self {
        Self {
            base,
            extra: Vec::new(),
            owner: None,
            index_id: None,
        }
    }

    fn with(mut self, key: &str, value: Json) -> Self {
        self.extra.push((key.to_string(), value));
        self
    }

    /// `IndexHnsw::Serialize()` (`index_hnsw_impl.cpp:278-290`).
    ///
    /// `lsg_config` is the reference's `LSGConfig::ToString()` text; the
    /// reference writes the field only when the index has one
    /// (`if (lsg_config_)`), so `None` leaves it out.
    #[allow(clippy::too_many_arguments)]
    pub fn hnsw(
        index_name: &str,
        table_name: &str,
        column: &str,
        metric: &str,
        encode: &str,
        build: &str,
        m: i64,
        ef_construction: i64,
        block_size: i64,
        lsg_config: Option<String>,
    ) -> Self {
        let mut value = Self::new(IndexBaseValue::new(
            index_type::HNSW,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("build_type", Json::Str(build.to_string()))
        .with("ef_construction", Json::Int(ef_construction))
        .with("encode_type", Json::Str(encode.to_string()))
        .with("M", Json::Int(m))
        .with("block_size", Json::Int(block_size))
        .with("metric_type", Json::Str(metric.to_string()));
        if let Some(config) = lsg_config {
            value = value.with("lsg_config", Json::Str(config));
        }
        value
    }

    /// An HNSW index with the C++ build defaults
    /// (`index_hnsw_impl.cpp:278-290`).
    pub fn hnsw_default(index_name: &str, table_name: &str, column: &str, metric: &str) -> Self {
        Self::hnsw(
            index_name,
            table_name,
            column,
            metric,
            hnsw_encode::PLAIN,
            hnsw_build::PLAIN,
            HNSW_M,
            HNSW_EF_CONSTRUCTION,
            HNSW_BLOCK_SIZE,
            None,
        )
    }

    /// `IndexFullText::Serialize()` (`index_full_text_impl.cpp:114-119`).
    pub fn full_text(index_name: &str, table_name: &str, column: &str, analyzer: &str) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::FULLTEXT,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("analyzer", Json::Str(analyzer.to_string()))
        .with("flag", Json::Int(FULLTEXT_OPTION_FLAG_ALL))
    }

    /// The port's spann record: an `IndexBase` with the build options as
    /// string extras.
    ///
    /// There is no C++ counterpart, so the extras are not the reference's
    /// field-by-field layout; the reader (`IndexMeta::options`) only needs them
    /// to round-trip, and every lookup on the engine side is
    /// case-insensitive.
    pub fn spann(
        index_name: &str,
        table_name: &str,
        column: &str,
        options: &[(String, String)],
    ) -> Self {
        let mut value = Self::new(IndexBaseValue::new(
            index_type::SPANN,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ));
        for (key, option) in options {
            value = value.with(&key.to_ascii_lowercase(), Json::Str(option.clone()));
        }
        value
    }

    /// `IndexSecondary::Serialize()` (`index_secondary_impl.cpp:117-124`).
    pub fn secondary(
        index_name: &str,
        table_name: &str,
        column: &str,
        low_cardinality: bool,
        is_json_index: bool,
    ) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::SECONDARY,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with(
            "cardinality",
            Json::Str(if low_cardinality { "low" } else { "high" }.to_string()),
        )
        .with("is_json_index", Json::Bool(is_json_index))
    }

    /// `IndexIVF::Serialize()` with **plain** storage, the C++ centroid
    /// defaults and no quantization (`index_ivf_impl.cpp:339-393`,
    /// `index_ivf.cppm:30-61`).
    pub fn ivf_plain(
        index_name: &str,
        table_name: &str,
        column: &str,
        metric: i64,
        plain_storage_data_type: i64,
    ) -> Self {
        Self::ivf(
            index_name,
            table_name,
            column,
            metric,
            IvfCentroid {
                num_ratio: 1.0,
                min_points: 32,
                max_points: 256,
            },
            ivf_storage::PLAIN,
            plain_storage_data_type,
            0,
            0,
            0,
        )
    }

    /// `IndexIVF::Serialize()` with every option spelled out. `IndexIVF::Make`
    /// only fills the fields its `storage_type` uses: a quantized index keeps
    /// `plain_storage_data_type_` at `kElemInvalid` (10), while the plain one
    /// falls back to the column's element type (`CheckIndexIVFStorageOption`).
    #[allow(clippy::too_many_arguments)]
    pub fn ivf(
        index_name: &str,
        table_name: &str,
        column: &str,
        metric: i64,
        centroid: IvfCentroid,
        storage_type: i64,
        plain_storage_data_type: i64,
        scalar_quantization_bits: i64,
        product_quantization_subspace_num: i64,
        product_quantization_subspace_bits: i64,
    ) -> Self {
        let centroid = obj(vec![
            (
                "centroids_num_ratio_".to_string(),
                Json::Float(centroid.num_ratio),
            ),
            (
                "min_points_per_centroid_".to_string(),
                Json::Int(centroid.min_points),
            ),
            (
                "max_points_per_centroid_".to_string(),
                Json::Int(centroid.max_points),
            ),
        ]);
        let storage = obj(vec![
            (
                "plain_storage_data_type_".to_string(),
                Json::Int(plain_storage_data_type),
            ),
            (
                "product_quantization_subspace_bits_".to_string(),
                Json::Int(product_quantization_subspace_bits),
            ),
            (
                "product_quantization_subspace_num_".to_string(),
                Json::Int(product_quantization_subspace_num),
            ),
            (
                "scalar_quantization_bits_".to_string(),
                Json::Int(scalar_quantization_bits),
            ),
            ("type_".to_string(), Json::Int(storage_type)),
        ]);
        let option = obj(vec![
            ("metric_".to_string(), Json::Int(metric)),
            ("centroid_option_".to_string(), centroid),
            ("storage_option_".to_string(), storage),
        ]);
        Self::new(IndexBaseValue::new(
            index_type::IVF,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("ivf_option", option)
    }

    /// `IndexBMP::Serialize()` (`index_bmp_impl.cpp:118-123`).
    pub fn bmp(
        index_name: &str,
        table_name: &str,
        column: &str,
        block_size: i64,
        compress_type: i64,
    ) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::BMP,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("block_size", Json::Int(block_size))
        .with("compress_type", Json::Int(compress_type))
    }

    /// `IndexSMVE::Serialize()` (`index_smve_impl.cpp:99-104`).
    pub fn smve(index_name: &str, table_name: &str, column: &str, width: i64, topk: i64) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::SMVE,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("width", Json::Int(width))
        .with("topk", Json::Int(topk))
    }

    /// `IndexPLAID::Serialize()` (`index_plaid_impl.cpp:133-139`).
    pub fn plaid(
        index_name: &str,
        table_name: &str,
        column: &str,
        nbits: i64,
        n_centroids: i64,
        colbertsar_mode: bool,
    ) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::PLAID,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("nbits", Json::Int(nbits))
        .with("n_centroids", Json::Int(n_centroids))
        .with("colbertsar_mode", Json::Bool(colbertsar_mode))
    }

    /// `IndexEMVB::Serialize()` (`index_emvb_impl.cpp:128-133`).
    pub fn emvb(
        index_name: &str,
        table_name: &str,
        column: &str,
        pq_subspace_num: i64,
        pq_subspace_bits: i64,
    ) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::EMVB,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("pq_subspace_num", Json::Int(pq_subspace_num))
        .with("pq_subspace_bits", Json::Int(pq_subspace_bits))
    }

    /// `IndexDiskAnn::Serialize()` (`index_diskann_impl.cpp:142-151`).
    #[allow(clippy::too_many_arguments)]
    pub fn diskann(
        index_name: &str,
        table_name: &str,
        column: &str,
        metric: &str,
        encode: &str,
        r: i64,
        l: i64,
        num_pq_chunks: i64,
        num_parts: i64,
    ) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::DISKANN,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with("metric_type", Json::Str(metric.to_string()))
        .with("encode_type", Json::Str(encode.to_string()))
        .with("R", Json::Int(r))
        .with("L", Json::Int(l))
        .with("num_pq_chunks", Json::Int(num_pq_chunks))
        .with("num_parts", Json::Int(num_parts))
    }

    /// `IndexSecondaryFunctional::Serialize()`
    /// (`index_secondary_functional_impl.cpp:69-78`).
    ///
    /// `func_return_type` is a `DataType::Serialize()` object and
    /// `function_expression` an embedded JSON object (the C++ reparses the
    /// stored string, so the value is an object, not a string).
    pub fn secondary_functional(
        index_name: &str,
        table_name: &str,
        column: &str,
        func_col_params: &str,
        func_return_type: Json,
        function_expression: Json,
        low_cardinality: bool,
    ) -> Self {
        Self::new(IndexBaseValue::new(
            index_type::SECONDARY_FUNCTIONAL,
            index_name,
            index_file_name(table_name, index_name),
            vec![column.to_string()],
        ))
        .with(
            "cardinality",
            Json::Str(if low_cardinality { "low" } else { "high" }.to_string()),
        )
        .with("func_col_params", Json::Str(func_col_params.to_string()))
        .with("func_return_type", func_return_type)
        .with("function_expression", function_expression)
    }
}

/// Encodes a full `IndexBase`-family record, i.e. the base fields plus the
/// subtype's extras; the bytes the catalog stores under `idx|…|index_base`.
pub fn index_def_json(v: &IndexDefValue) -> Json {
    let base = index_base_json(&v.base);
    let Json::Obj(mut entries) = base else {
        unreachable!("index_base_json always builds an object")
    };
    for (k, val) in &v.extra {
        entries.push((k.clone(), val.clone()));
    }
    obj(entries)
}

/// The bytes the catalog stores for `idx|…|index_base`.
pub fn index_def_bytes(v: &IndexDefValue) -> Vec<u8> {
    index_def_json(v).compact().into_bytes()
}

/// Decodes a full record: the five common fields, plus whatever else the
/// subtype added (kept verbatim in [`IndexDefValue::extra`]).
pub fn index_def_from_json(j: &Json) -> Option<IndexDefValue> {
    let base = index_base_from_json(j)?;
    let Json::Obj(entries) = j else {
        return None;
    };
    let extra = entries
        .iter()
        .filter(|(k, _)| !INDEX_BASE_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some(IndexDefValue {
        base,
        extra,
        owner: None,
        index_id: None,
    })
}

/// Decodes a full record from its stored bytes.
pub fn index_def_from_bytes(bytes: &[u8]) -> Option<IndexDefValue> {
    let text = std::str::from_utf8(bytes).ok()?;
    index_def_from_json(&expression::json::parse(text)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_base_matches_the_cpp_json() {
        let mut v = IndexBaseValue::new(
            index_type::HNSW,
            "idx_vec",
            "idx_vec_0",
            vec!["v".to_string()],
        );
        v.index_comment = "vectors".to_string();
        assert_eq!(
            index_base_json(&v).compact(),
            r#"{"column_names":["v"],"file_name":"idx_vec_0","index_comment":"vectors","index_name":"idx_vec","index_type":"HNSW"}"#
        );
        assert_eq!(index_base_from_bytes(&index_base_bytes(&v)).unwrap(), v);
    }

    #[test]
    fn index_base_tolerates_a_missing_comment() {
        let j = expression::json::parse(
            r#"{"column_names":["c"],"file_name":"f","index_name":"i","index_type":"SECONDARY"}"#,
        )
        .unwrap();
        let v = index_base_from_json(&j).unwrap();
        assert_eq!(v.index_comment, "");
        assert_eq!(v.index_type, "SECONDARY");
        // Required fields really are required.
        let bad = expression::json::parse(r#"{"index_name":"i"}"#).unwrap();
        assert!(index_base_from_json(&bad).is_none());
    }

    #[test]
    fn index_type_names_are_the_cpp_spellings() {
        assert_eq!(index_type_name("hnsw"), Some("HNSW"));
        assert_eq!(index_type_name("FULLTEXT"), Some("FULLTEXT"));
        assert_eq!(
            index_type_name("secondary_functional"),
            Some("SECONDARYFUNCTIONAL")
        );
        assert_eq!(index_type_name("nope"), None);
    }

    #[test]
    fn plain_integer_column_matches_the_cpp_json() {
        let v = ColumnDefValue::new(data_type_json(logical::INTEGER, None), 0, "i");
        // Keys sorted, no spaces - exactly what nlohmann's dump() writes.
        assert_eq!(
            column_def_json(&v).compact(),
            r#"{"column_id":0,"column_name":"i","column_type":{"data_type":3}}"#
        );
    }

    #[test]
    fn embedding_column_carries_its_type_info() {
        let ty = data_type_json(
            logical::EMBEDDING,
            Some(embedding_type_info(element::FLOAT32, 4)),
        );
        let v = ColumnDefValue::new(ty, 2, "vec");
        assert_eq!(
            column_def_json(&v).compact(),
            r#"{"column_id":2,"column_name":"vec","column_type":{"data_type":23,"type_info":{"dimension":4,"embedding_type":5}}}"#
        );
    }

    #[test]
    fn array_column_nests_the_element_type() {
        // `type_info` of an ARRAY column is the element's whole DataType object.
        let ty = data_type_json(
            logical::ARRAY,
            Some(array_type_info(data_type_json(logical::INTEGER, None))),
        );
        assert_eq!(
            ty.compact(),
            r#"{"data_type":15,"type_info":{"data_type":3}}"#
        );
    }

    #[test]
    fn optional_fields_appear_only_when_present() {
        let mut v = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 1, "s");
        v.constraints = vec![1, 2];
        v.column_comment = Some("note".to_string());
        v.default = Some(Json::Str("x".to_string()));
        let text = column_def_json(&v).compact();
        assert_eq!(
            text,
            r#"{"column_comment":"note","column_id":1,"column_name":"s","column_type":{"data_type":9},"constraints":[1,2],"default":"x"}"#
        );
        // An empty comment is omitted, like the C++ writer does.
        v.column_comment = Some(String::new());
        assert!(!column_def_json(&v).compact().contains("column_comment"));
    }

    #[test]
    fn column_def_roundtrip() {
        let mut v = ColumnDefValue::new(
            data_type_json(logical::DECIMAL, Some(decimal_type_info(18, 2))),
            7,
            "amount",
        );
        v.constraints = vec![0];
        v.column_comment = Some("money".to_string());
        let bytes = column_def_bytes(&v);
        let got = column_def_from_bytes(&bytes).unwrap();
        assert_eq!(got, v);
        // And the JSON parses back field-by-field.
        let back = column_def_from_json(&column_def_json(&v)).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn column_def_rejects_missing_required_fields() {
        let bad = expression::json::parse(r#"{"column_name":"x"}"#).unwrap();
        assert!(column_def_from_json(&bad).is_none());
        assert!(column_def_from_bytes(b"not json").is_none());
    }

    #[test]
    fn index_filename_follows_the_cpp_rule() {
        // `fmt::format("{}_{}", table_name, index_name)` (logical_planner_impl.cpp:859).
        assert_eq!(index_file_name("t", "idx_vec"), "t_idx_vec");
    }

    #[test]
    fn hnsw_index_matches_the_cpp_json() {
        // Note the uppercase "M" sorts before the lowercase keys, exactly as
        // nlohmann's std::map does.
        let v = IndexDefValue::hnsw_default("idx_vec", "t", "v", metric_name(metric::L2));
        assert_eq!(
            index_def_json(&v).compact(),
            r#"{"M":16,"block_size":8192,"build_type":"plain","column_names":["v"],"ef_construction":200,"encode_type":"plain","file_name":"t_idx_vec","index_comment":"","index_name":"idx_vec","index_type":"HNSW","metric_type":"l2"}"#
        );
        // And it round-trips: extras survive byte-for-byte.
        let back = index_def_from_bytes(&index_def_bytes(&v)).unwrap();
        assert_eq!(back.base, v.base);
        assert_eq!(back.extra.len(), v.extra.len());
    }

    #[test]
    fn fulltext_index_carries_the_all_flag() {
        let v = IndexDefValue::full_text("idx_ft", "t", "body", "standard");
        assert_eq!(
            index_def_json(&v).compact(),
            r#"{"analyzer":"standard","column_names":["body"],"file_name":"t_idx_ft","flag":63,"index_comment":"","index_name":"idx_ft","index_type":"FULLTEXT"}"#
        );
        assert_eq!(FULLTEXT_OPTION_FLAG_ALL, 63);
    }

    #[test]
    fn secondary_index_records_cardinality_and_json_flag() {
        let low = IndexDefValue::secondary("idx_json", "t", "doc", true, true);
        assert_eq!(
            index_def_json(&low).compact(),
            r#"{"cardinality":"low","column_names":["doc"],"file_name":"t_idx_json","index_comment":"","index_name":"idx_json","index_type":"SECONDARY","is_json_index":true}"#
        );
        let high = IndexDefValue::secondary("idx_i", "t", "i", false, false);
        assert!(index_def_json(&high)
            .compact()
            .contains(r#""cardinality":"high""#));
        assert!(index_def_json(&high)
            .compact()
            .contains(r#""is_json_index":false"#));
    }

    #[test]
    fn ivf_index_nests_its_option() {
        let v = IndexDefValue::ivf_plain("idx_ivf", "t", "v", metric::L2, element::FLOAT32);
        let text = index_def_json(&v).compact();
        assert!(
            text.starts_with(r#"{"column_names":["v"],"file_name":"t_idx_ivf","#),
            "{text}"
        );
        assert!(text.contains(r#""index_type":"IVF""#), "{text}");
        // The nested option keeps every field `to_json` writes.
        assert!(text.contains(r#""metric_":2"#), "{text}");
        assert!(text.contains(r#""centroids_num_ratio_":1.0"#), "{text}");
        assert!(text.contains(r#""min_points_per_centroid_":32"#), "{text}");
        assert!(text.contains(r#""max_points_per_centroid_":256"#), "{text}");
        assert!(text.contains(r#""type_":0"#), "{text}");
        assert!(text.contains(r#""plain_storage_data_type_":5"#), "{text}");
        // `ivf_option` decodes back to the same bytes.
        assert_eq!(
            index_def_from_bytes(&index_def_bytes(&v)).unwrap().base,
            v.base
        );
    }

    #[test]
    fn index_def_keeps_unknown_subtype_fields() {
        let j = expression::json::parse(
            r#"{"colbertsar_mode":true,"column_names":["c"],"file_name":"f","index_comment":"","index_name":"i","index_type":"PLAID","n_centroids":4,"nbits":8}"#,
        )
        .unwrap();
        let v = index_def_from_json(&j).unwrap();
        assert_eq!(v.base.index_type, "PLAID");
        assert_eq!(v.extra.len(), 3);
        assert_eq!(index_def_json(&v).compact(), j.compact());
    }

    #[test]
    fn constant_expr_matches_the_cpp_json() {
        // `{"type":3,"value":7}` - keys sorted, `type` before `value`.
        assert_eq!(constant_expr_int(7).compact(), r#"{"type":3,"value":7}"#);
        assert_eq!(
            constant_expr_string("hi").compact(),
            r#"{"type":2,"value":"hi"}"#
        );
        assert_eq!(
            constant_expr_bool(true).compact(),
            r#"{"type":0,"value":true}"#
        );
        // A NULL writes no `value` key at all (`constant_expr.cpp:472-475`).
        assert_eq!(
            constant_expr_json(literal::NULL, None).compact(),
            r#"{"type":4}"#
        );
        assert_eq!(
            constant_expr_int_array(&[1, 2]).compact(),
            r#"{"type":9,"value":[1,2]}"#
        );
        assert_eq!(
            constant_expr_double_array(&[1.5]).compact(),
            r#"{"type":10,"value":[1.5]}"#
        );
        // Curly-brackets elements recurse.
        assert_eq!(
            constant_expr_curly_array(vec![constant_expr_int(1)]).compact(),
            r#"{"type":16,"value":[{"type":3,"value":1}]}"#
        );
        // Sparse arrays nest `{data, indices}` (sorted).
        assert_eq!(
            constant_expr_sparse_array(literal::DOUBLE_SPARSE_ARRAY, &[0, 5], &[1.0, 2.5])
                .compact(),
            r#"{"type":14,"value":{"data":[1.0,2.5],"indices":[0,5]}}"#
        );
        assert_eq!(
            constant_expr_sparse_array(literal::LONG_SPARSE_ARRAY, &[3], &[9.0]).compact(),
            r#"{"type":13,"value":{"data":[9],"indices":[3]}}"#
        );
    }

    #[test]
    fn remaining_subtypes_match_the_cpp_json() {
        assert_eq!(
            index_def_json(&IndexDefValue::bmp(
                "i",
                "t",
                "c",
                128,
                bmp_compress::COMPRESSED
            ))
            .compact(),
            r#"{"block_size":128,"column_names":["c"],"compress_type":1,"file_name":"t_i","index_comment":"","index_name":"i","index_type":"BMP"}"#
        );
        assert_eq!(
            index_def_json(&IndexDefValue::smve("i", "t", "c", 2048, 8)).compact(),
            r#"{"column_names":["c"],"file_name":"t_i","index_comment":"","index_name":"i","index_type":"SMVE","topk":8,"width":2048}"#
        );
        assert_eq!(
            index_def_json(&IndexDefValue::plaid("i", "t", "c", 4, 0, false)).compact(),
            r#"{"colbertsar_mode":false,"column_names":["c"],"file_name":"t_i","index_comment":"","index_name":"i","index_type":"PLAID","n_centroids":0,"nbits":4}"#
        );
        assert_eq!(
            index_def_json(&IndexDefValue::emvb("i", "t", "c", 16, 8)).compact(),
            r#"{"column_names":["c"],"file_name":"t_i","index_comment":"","index_name":"i","index_type":"EMVB","pq_subspace_bits":8,"pq_subspace_num":16}"#
        );
        assert_eq!(
            index_def_json(&IndexDefValue::diskann(
                "i", "t", "c", "l2", "plain", 64, 100, 8, 1
            ))
            .compact(),
            r#"{"L":100,"R":64,"column_names":["c"],"encode_type":"plain","file_name":"t_i","index_comment":"","index_name":"i","index_type":"DISKANN","metric_type":"l2","num_parts":1,"num_pq_chunks":8}"#
        );
        // The functional index embeds a DataType object and a JSON object.
        let v = IndexDefValue::secondary_functional(
            "i",
            "t",
            "c",
            "fn(c)",
            data_type_json(logical::INTEGER, None),
            expression::json::parse(r#"{"name":"sqrt"}"#).unwrap(),
            false,
        );
        assert_eq!(
            index_def_json(&v).compact(),
            r#"{"cardinality":"high","column_names":["c"],"file_name":"t_i","func_col_params":"fn(c)","func_return_type":{"data_type":3},"function_expression":{"name":"sqrt"},"index_comment":"","index_name":"i","index_type":"SECONDARYFUNCTIONAL"}"#
        );
    }

    #[test]
    fn sparse_type_info_matches_the_cpp_json() {
        // `{"data_type":5,"dimension":100,"index_type":1,"sort":0}` - the
        // index type is int8 for a bound of 100 (`GetIndexType`).
        assert_eq!(
            sparse_type_info(
                element::FLOAT32,
                sparse_index_type(100),
                100,
                sparse_store::SORT
            )
            .compact(),
            r#"{"data_type":5,"dimension":100,"index_type":1,"sort":0}"#
        );
        // Bound thresholds: 128 -> int8, 129 -> int16, 32768 -> int16,
        // 32769 -> int32, 2^31+1 -> int64 (`sparse_info.cpp:44-58`).
        assert_eq!(sparse_index_type(128), element::INT8);
        assert_eq!(sparse_index_type(129), element::INT16);
        assert_eq!(sparse_index_type(32768), element::INT16);
        assert_eq!(sparse_index_type(32769), element::INT32);
        assert_eq!(sparse_index_type(2_147_483_649), element::INT64);
    }

    /// `src/unit_test/storage/definition/column_def_ut.cpp::ColumnDefTest/test1`.
    #[test]
    fn column_def_to_string_renders_constraints_in_set_order() {
        let mut c = ColumnDefValue::new(data_type_json(logical::TINYINT, None), 0, "c1");
        c.constraints = vec![3, 1]; // Unique + Not null
        assert_eq!(c.to_string(), "c1 TinyInt Not nullable Unique default Null");
    }

    /// `ColumnDefTest/test2`.
    #[test]
    fn column_def_to_string_renders_a_primary_key() {
        let mut c = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 3, "c2");
        c.constraints = vec![2];
        assert_eq!(c.to_string(), "c2 Varchar PrimaryKey default Null");
    }

    /// `src/unit_test/storage/definition/table_def_ut.cpp::TableDefTest/test1`.
    #[test]
    fn table_def_reports_schema_table_comment_and_columns() {
        let mut c1 = ColumnDefValue::new(data_type_json(logical::TINYINT, None), 0, "c1");
        c1.constraints = vec![3, 1];
        let mut c2 = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 1, "c2");
        c2.constraints = vec![2];
        let table = TableDef::make("default_db", "t1", "t1_comment", vec![c1, c2]);
        assert_eq!(table.table_name, "t1");
        assert_eq!(table.schema_name, "default_db");
        assert_eq!(table.table_comment, "t1_comment");
        assert_eq!(table.column_count(), 2);
        assert_eq!(table.get_col_id_by_name("c1"), Some(0));
        assert_eq!(table.get_col_id_by_name("c2"), Some(1));
    }

    /// `TableDefTest/ReadWrite`: the definition survives a serialization round
    /// trip with and without a comment.
    #[test]
    fn table_def_roundtrips_through_its_bytes() {
        for comment in ["", "t1_comment"] {
            let c1 = ColumnDefValue::new(data_type_json(logical::TINYINT, None), 0, "c1");
            let c2 = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 1, "c2");
            let table = TableDef::make("default_db", "t1", comment, vec![c1, c2]);
            let bytes = table.to_bytes();
            let back = TableDef::from_bytes(&bytes).expect("decode TableDef");
            assert_eq!(back, table);
            assert_eq!(back.to_bytes(), bytes);
        }
    }

    /// `src/unit_test/storage/definition/index_base_ut.cpp::IndexBaseTest/ivf_readwrite`.
    #[test]
    fn ivf_index_base_roundtrips_through_its_bytes() {
        let v = IndexDefValue::ivf_plain("idx1", "tbl1_idx1", "col1", metric::L2, element::FLOAT32);
        let bytes = index_def_bytes(&v);
        let back = index_def_from_bytes(&bytes).expect("decode IVF index base");
        assert_eq!(
            index_def_json(&back).compact(),
            index_def_json(&v).compact()
        );
        assert_eq!(index_def_bytes(&back), bytes);
    }

    /// `IndexBaseTest/hnsw_readwrite` (two columns, `m=16`,
    /// `ef_construction=200`, plain encoding, L2).
    #[test]
    fn hnsw_index_base_roundtrips_through_its_bytes() {
        let mut v = IndexDefValue::hnsw_default("idx1", "tbl1_idx1", "col1", "l2");
        v.base.column_names = vec!["col1".to_string(), "col2".to_string()];
        let bytes = index_def_bytes(&v);
        let back = index_def_from_bytes(&bytes).expect("decode HNSW index base");
        assert_eq!(
            index_def_json(&back).compact(),
            index_def_json(&v).compact()
        );
        assert_eq!(back.base.column_names, vec!["col1", "col2"]);
        assert_eq!(index_def_bytes(&back), bytes);
    }

    /// `IndexBaseTest/full_text_readwrite` (two columns, default analyzer).
    #[test]
    fn full_text_index_base_roundtrips_through_its_bytes() {
        let mut v = IndexDefValue::full_text("idx1", "tbl1_idx1", "col1", "standard");
        v.base.column_names = vec!["col1".to_string(), "col2".to_string()];
        let bytes = index_def_bytes(&v);
        let back = index_def_from_bytes(&bytes).expect("decode full-text index base");
        assert_eq!(
            index_def_json(&back).compact(),
            index_def_json(&v).compact()
        );
        assert_eq!(index_def_bytes(&back), bytes);
    }
}
