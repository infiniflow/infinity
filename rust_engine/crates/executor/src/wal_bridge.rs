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

//! The WAL bridge: every `WalCmd` the engine writes, and the replay that puts a
//! recovered directory back the way the reference does.
//!
//! Two directions live here because they are the same mapping read backwards:
//!
//! * **out** - a DDL turns its catalog batch into the reference's typed command
//!   (`create_table_command_from_batch` and friends), so the log matches the
//!   reference frame for frame;
//! * **in** - a replayed command re-creates the catalog records it described.
//!
//! Replay is not DDL-only: the log also carries DML. `Append`/`Delete` reach the
//! blocks through `TxnManager::recover_into` + `apply_replayed_rows` (the block
//! files keep the row data, the command names the commit ts and the slots), and
//! `Import`/`Compact`/`DumpIndex` describe the segment and chunk metadata that
//! the catalog store keeps log-less, so those have to be replayed here too.
//!
//! The build direction starts from the per-column catalog records.
//! The per-column record (`tbl|col|{db}|{tbl}|{name}|{ts}`) is JSON:
//! ```json
//! {"column_id":0,"column_name":"id",
//!  "column_type":{"data_type":3},"default":{"type":4}}
//! ```
//! `data_type` is the `LogicalType` discriminant; `type_info` carries the
//! embedding/sparse/decimal payload. The default's `type` is a `LiteralType`
//! discriminant (`4` = null).
//!
//! Uses the crate's own JSON (`expression::json`) — the workspace
//! does not depend on `serde_json`.

use crate::Value;
use expression::json::{extract, parse, Json};
use storage::wal::ddl_def::{
    ColumnDef, ConstantExpr, ConstraintType, DataType, EmbeddingDataType, LogicalType,
    SparseStoreType, TableDef, TypeInfo,
};

fn as_i64(j: Option<&Json>) -> Option<i64> {
    match j {
        Some(Json::Int(v)) => Some(*v),
        Some(Json::Float(v)) => Some(*v as i64),
        _ => None,
    }
}

fn as_str(j: Option<&Json>) -> Option<&str> {
    match j {
        Some(Json::Str(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// One column's catalog record, decoded.
pub struct ColumnRecord {
    doc: Json,
}

impl ColumnRecord {
    /// Parses the stored JSON of one `tbl|col|…` record.
    pub fn from_json(text: &str) -> Option<Self> {
        Some(Self { doc: parse(text)? })
    }

    pub fn id(&self) -> i64 {
        as_i64(extract(&self.doc, ".column_id")).unwrap_or(0)
    }

    pub fn name(&self) -> String {
        as_str(extract(&self.doc, ".column_name"))
            .unwrap_or("")
            .to_string()
    }

    pub fn to_column_def(&self) -> ColumnDef {
        ColumnDef {
            id: self.id(),
            column_type: self.column_type(),
            name: self.name(),
            constraints: vec![],
            comment: String::new(),
            default_expr: self.default_expr(),
            build_bloom_filter: false,
        }
    }

    fn column_type(&self) -> DataType {
        data_type_from_json(extract(&self.doc, ".column_type"))
    }

    fn default_expr(&self) -> ConstantExpr {
        let literal = as_i64(extract(&self.doc, ".default.type")).unwrap_or(4);
        let value = extract(&self.doc, ".default.value");
        match literal {
            0 => ConstantExpr::Boolean(matches!(value, Some(Json::Bool(true)))),
            1 => ConstantExpr::Double(as_i64(value).unwrap_or(0) as f64),
            2 => ConstantExpr::String(as_str(value).unwrap_or("").to_string()),
            3 => ConstantExpr::Integer(as_i64(value).unwrap_or(0)),
            _ => ConstantExpr::Null,
        }
    }
}

/// Builds a `TableDef` from the table's per-column records (ordered by id).
pub fn table_def_from_columns(
    schema_name: &str,
    table_name: &str,
    columns: &[ColumnRecord],
) -> TableDef {
    TableDef {
        schema_name: schema_name.to_string(),
        table_name: table_name.to_string(),
        table_comment: String::new(),
        columns: columns.iter().map(ColumnRecord::to_column_def).collect(),
    }
}

use storage::WalCmd;

/// Builds a reference `DataType` from the catalog's `column_type` object
/// (`{"data_type": <LogicalType>, "type_info": {...}}`).
pub fn data_type_from_json(doc: Option<&Json>) -> DataType {
    let doc = doc.cloned().unwrap_or(Json::Null);
    let logical_type =
        LogicalType::from_discriminant(as_i64(extract(&doc, ".data_type")).unwrap_or(36) as i8);
    let info = |key: &str| as_i64(extract(&doc, &format!(".type_info.{key}")));
    let type_info = match logical_type {
        LogicalType::Embedding
        | LogicalType::Tensor
        | LogicalType::TensorArray
        | LogicalType::MultiVector => TypeInfo::Embedding {
            element_type: EmbeddingDataType::from_discriminant(
                info("embedding_type").unwrap_or(10) as i8,
            ),
            dimension: info("dimension").unwrap_or(0) as i32,
        },
        LogicalType::Sparse => TypeInfo::Sparse {
            data_type: EmbeddingDataType::from_discriminant(info("data_type").unwrap_or(10) as i8),
            index_type: EmbeddingDataType::from_discriminant(info("index_type").unwrap_or(10) as i8),
            dimension: info("dimension").unwrap_or(0),
            store_type: SparseStoreType::from_discriminant(info("sort").unwrap_or(2) as i8),
        },
        LogicalType::Decimal => TypeInfo::Decimal {
            precision: info("precision").unwrap_or(0),
            scale: info("scale").unwrap_or(0),
        },
        // An ARRAY's catalog `type_info` is the element's whole DataType
        // object (`catalog::value_format::array_type_info`), so the element
        // has to be converted recursively to keep nested arrays and any
        // element type parameters. A missing or unknown element type stays
        // `Invalid` through the same discriminant fallback as every other
        // type instead of being defaulted to a concrete type.
        LogicalType::Array => {
            TypeInfo::Array(Box::new(data_type_from_json(extract(&doc, ".type_info"))))
        }
        _ => TypeInfo::None,
    };
    DataType {
        logical_type,
        type_info,
    }
}

/// [`data_type_from_json`] from the declared type text (`VECTOR,4,FLOAT`).
pub fn data_type_of_text(text: &str) -> Option<DataType> {
    let doc = catalog::layout::data_type_of_text(text)?;
    Some(data_type_from_json(Some(&doc)))
}

/// Detects a `CREATE TABLE` batch and turns it into the reference's typed
/// `WalCmdCreateTableV2`, so the WAL carries the reference bytes instead of a
/// `KvBatch`. Returns `None` for any other DDL (CreateIndex, Drop, …).
///
/// The catalog writes are still applied to the store by `commit_at`; replay
/// deliberately skips typed DDL (the catalog is durable at commit), so this
/// only changes the WAL's bytes.
/// `table_name` is the table the statement created: the batch holds the whole
/// C++ layout (the DDL mirrors it, `Catalog::capture`), so "the last table
/// record" is not the new one as soon as the catalog has more than one.
pub fn create_table_command_from_batch(
    batch: &[(Vec<u8>, Option<Vec<u8>>)],
    db_name: &str,
    table_name: &str,
) -> Option<WalCmd> {
    // catalog|tbl|{db_id}|{name}|{ts}; the table id is the value.
    let prefix = "catalog|tbl|";
    let mut hit: Option<(String, String)> = None;
    for (k, v) in batch {
        let Ok(key) = std::str::from_utf8(k) else {
            continue;
        };
        let Some(rest) = key.strip_prefix(prefix) else {
            continue;
        };
        let parts: Vec<&str> = rest.split('|').collect();
        if parts.len() < 3 || parts[1] != table_name {
            continue;
        }
        let Some(value) = v.as_ref() else { continue };
        hit = Some((
            parts[0].to_string(),
            String::from_utf8_lossy(value).into_owned(),
        ));
    }
    let (db_id, table_id) = hit?;
    let mut cols: Vec<(i64, ColumnRecord)> = Vec::new();
    let has_index = batch.iter().any(|(k, v)| {
        v.is_some()
            && std::str::from_utf8(k)
                .map(|key| key.starts_with(&format!("catalog|idx|{db_id}|{table_id}|")))
                .unwrap_or(false)
    });
    for (k, v) in batch {
        let Ok(key) = std::str::from_utf8(k) else {
            continue;
        };
        if !key.starts_with(&format!("tbl|col|{db_id}|{table_id}|")) {
            continue;
        }
        if let Some(value) = v.as_ref() {
            if let Ok(text) = std::str::from_utf8(value) {
                if let Some(rec) = ColumnRecord::from_json(text) {
                    cols.push((rec.id(), rec));
                }
            }
        }
    }
    if has_index || cols.is_empty() {
        return None;
    }
    let table_name = table_name.to_string();
    cols.sort_by_key(|(id, _)| *id);
    let ordered: Vec<ColumnRecord> = cols.into_iter().map(|(_, r)| r).collect();
    // The database name comes from the statement, not from the batch: the
    // DDL's catalog writes are incremental and carry no db record, so a
    // table created outside default_db used to be logged under default_db
    // and the replay then looked for it there.
    let td = table_def_from_columns(db_name, &table_name, &ordered);
    Some(WalCmd::CreateTable {
        db_name: db_name.to_string(),
        db_id,
        table_id,
        table_def: td,
    })
}

/// Maps the port's `idx|{db}|{tbl}|{idx_id}|index_base` JSON to a full
/// reference `IndexDef` (base + the per-type option fields the record carries).
///
/// IVF's `IndexIVFOption` is a 32-byte POD copied as one blob; its five padding
/// bytes are written as zero by both engines (`IndexIVF::WriteAdv` zeroes them),
/// so the payload is comparable. EMVB/PLAID/SMVE write their handful of scalars
/// field by field. DiskANN is not ported, so that kind falls back to the
/// `KvBatch`.
pub fn index_def_from_json(text: &str) -> Option<storage::wal::index_def::IndexDef> {
    let doc = parse(text)?;
    let type_text = as_str(extract(&doc, ".index_type"))?;
    let index_type = parse_wal_index_type(type_text)?;
    let base = parse_wal_index_base(&doc, index_type)?;
    match index_type {
        storage::wal::index_def::IndexType::Secondary => parse_wal_secondary_def(&doc, base),
        storage::wal::index_def::IndexType::FullText => Some(parse_wal_fulltext_def(&doc, base)),
        storage::wal::index_def::IndexType::Bmp => Some(parse_wal_bmp_def(&doc, base)),
        storage::wal::index_def::IndexType::Emvb => Some(parse_wal_emvb_def(&doc, base)),
        storage::wal::index_def::IndexType::Plaid => Some(parse_wal_plaid_def(&doc, base)),
        storage::wal::index_def::IndexType::Smve => Some(parse_wal_smve_def(&doc, base)),
        storage::wal::index_def::IndexType::Ivf => Some(parse_wal_ivf_def(&doc, base)),
        storage::wal::index_def::IndexType::Hnsw => Some(parse_wal_hnsw_def(&doc, base)),
        _ => None,
    }
}

fn parse_wal_index_type(type_text: &str) -> Option<storage::wal::index_def::IndexType> {
    use storage::wal::index_def::IndexType;
    const TYPES: &[(&str, IndexType)] = &[
        ("SECONDARY", IndexType::Secondary),
        ("FULLTEXT", IndexType::FullText),
        ("HNSW", IndexType::Hnsw),
        ("BMP", IndexType::Bmp),
        ("IVF", IndexType::Ivf),
        ("EMVB", IndexType::Emvb),
        ("PLAID", IndexType::Plaid),
        ("SMVE", IndexType::Smve),
    ];
    TYPES
        .iter()
        .find_map(|(name, ty)| (*name == type_text).then_some(*ty))
}

fn parse_wal_index_base(
    doc: &Json,
    index_type: storage::wal::index_def::IndexType,
) -> Option<storage::wal::index_def::IndexBase> {
    use storage::wal::index_def::IndexBase;
    let column_names = match extract(doc, ".column_names") {
        Some(Json::Arr(items)) => items
            .iter()
            .filter_map(|x| as_str(Some(x)).map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    Some(IndexBase {
        index_type,
        index_name: as_str(extract(doc, ".index_name"))?.to_string(),
        index_comment: as_str(extract(doc, ".index_comment"))
            .unwrap_or("")
            .to_string(),
        file_name: as_str(extract(doc, ".file_name")).unwrap_or("").to_string(),
        column_names,
    })
}

fn parse_wal_secondary_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> Option<storage::wal::index_def::IndexDef> {
    Some(storage::wal::index_def::IndexDef::Secondary {
        base,
        cardinality: as_i64(extract(doc, ".cardinality").or(None))
            .map(|v| v as u8)
            .unwrap_or(0),
        is_json: matches!(extract(doc, ".is_json_index"), Some(Json::Bool(true))),
    })
}

fn parse_wal_fulltext_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> storage::wal::index_def::IndexDef {
    storage::wal::index_def::IndexDef::FullText {
        base,
        analyzer: as_str(extract(doc, ".analyzer")).unwrap_or("").to_string(),
        flag: as_i64(extract(doc, ".flag")).unwrap_or(0) as u8,
    }
}

fn parse_wal_bmp_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> storage::wal::index_def::IndexDef {
    storage::wal::index_def::IndexDef::Bmp {
        base,
        block_size: as_i64(extract(doc, ".block_size")).unwrap_or(0) as u64,
        compress_type: as_i64(extract(doc, ".compress_type")).unwrap_or(0) as i8,
    }
}

fn parse_wal_emvb_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> storage::wal::index_def::IndexDef {
    storage::wal::index_def::IndexDef::Emvb {
        base,
        residual_pq_subspace_num: as_i64(extract(doc, ".pq_subspace_num")).unwrap_or(0) as u32,
        residual_pq_subspace_bits: as_i64(extract(doc, ".pq_subspace_bits")).unwrap_or(0) as u32,
    }
}

fn parse_wal_plaid_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> storage::wal::index_def::IndexDef {
    storage::wal::index_def::IndexDef::Plaid {
        base,
        nbits: as_i64(extract(doc, ".nbits")).unwrap_or(4) as u32,
        n_centroids: as_i64(extract(doc, ".n_centroids")).unwrap_or(0) as u32,
        colbertsar_mode: matches!(extract(doc, ".colbertsar_mode"), Some(Json::Bool(true))),
    }
}

fn parse_wal_smve_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> storage::wal::index_def::IndexDef {
    storage::wal::index_def::IndexDef::Smve {
        base,
        width: as_i64(extract(doc, ".width")).unwrap_or(2048) as u32,
        topk: as_i64(extract(doc, ".topk")).unwrap_or(8) as u32,
    }
}

fn parse_wal_ivf_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> storage::wal::index_def::IndexDef {
    use storage::wal::index_def::{IvfStorageType, MetricType};
    let metric_type = match as_i64(extract(doc, ".ivf_option.metric_")).unwrap_or(3) {
        0 => MetricType::Cosine,
        1 => MetricType::InnerProduct,
        2 => MetricType::L2,
        _ => MetricType::Invalid,
    };
    let centroids_num_ratio =
        match extract(doc, ".ivf_option.centroid_option_.centroids_num_ratio_") {
            Some(Json::Float(v)) => *v as f32,
            Some(Json::Int(v)) => *v as f32,
            _ => 1.0,
        };
    let storage_type = match as_i64(extract(doc, ".ivf_option.storage_option_.type_")).unwrap_or(0)
    {
        1 => IvfStorageType::ScalarQuantization,
        2 => IvfStorageType::ProductQuantization,
        _ => IvfStorageType::Plain,
    };
    let plain_storage_data_type = storage::wal::ddl_def::EmbeddingDataType::from_discriminant(
        as_i64(extract(
            doc,
            ".ivf_option.storage_option_.plain_storage_data_type_",
        ))
        .unwrap_or(10) as i8,
    );
    storage::wal::index_def::IndexDef::Ivf {
        base,
        metric_type,
        centroids_num_ratio,
        min_points_per_centroid: as_i64(extract(
            doc,
            ".ivf_option.centroid_option_.min_points_per_centroid_",
        ))
        .unwrap_or(32) as u32,
        max_points_per_centroid: as_i64(extract(
            doc,
            ".ivf_option.centroid_option_.max_points_per_centroid_",
        ))
        .unwrap_or(256) as u32,
        storage_type,
        plain_storage_data_type,
        scalar_quantization_bits: as_i64(extract(
            doc,
            ".ivf_option.storage_option_.scalar_quantization_bits_",
        ))
        .unwrap_or(0) as u32,
        product_quantization_subspace_num: as_i64(extract(
            doc,
            ".ivf_option.storage_option_.product_quantization_subspace_num_",
        ))
        .unwrap_or(0) as u32,
        product_quantization_subspace_bits: as_i64(extract(
            doc,
            ".ivf_option.storage_option_.product_quantization_subspace_bits_",
        ))
        .unwrap_or(0) as u32,
    }
}

fn parse_wal_hnsw_def(
    doc: &Json,
    base: storage::wal::index_def::IndexBase,
) -> storage::wal::index_def::IndexDef {
    use storage::wal::index_def::{HnswBuildType, HnswEncodeType, MetricType};
    let metric_type = match as_str(extract(doc, ".metric_type")).unwrap_or("") {
        "l2" => MetricType::L2,
        "ip" => MetricType::InnerProduct,
        "cosine" => MetricType::Cosine,
        _ => MetricType::Invalid,
    };
    let encode_type = match as_str(extract(doc, ".encode_type")).unwrap_or("plain") {
        "plain" => HnswEncodeType::Plain,
        "lvq" => HnswEncodeType::Lvq,
        "rabitq" => HnswEncodeType::Rabitq,
        _ => HnswEncodeType::Invalid,
    };
    let build_type = match as_str(extract(doc, ".build_type")).unwrap_or("plain") {
        "plain" => HnswBuildType::Plain,
        "lsg" => HnswBuildType::Lsg,
        _ => HnswBuildType::Invalid,
    };
    storage::wal::index_def::IndexDef::Hnsw {
        base,
        metric_type,
        encode_type,
        build_type,
        m: as_i64(extract(doc, ".M")).unwrap_or(0) as u64,
        ef_construction: as_i64(extract(doc, ".ef_construction")).unwrap_or(0) as u64,
        block_size: as_i64(extract(doc, ".block_size")).unwrap_or(0) as u64,
        // `IndexHnsw::Serialize` writes this text only when the index has a
        // config (`if (lsg_config_)`), so its absence is the empty optional.
        lsg: as_str(extract(doc, ".lsg_config")).and_then(index::lsg::LsgConfig::parse),
    }
}

/// Detects a `CREATE INDEX` batch for a **secondary** index and turns it into
/// the reference's `WalCmdCreateIndexV2`. Other index kinds need their own
/// option structs (`IndexIVFOption`, HNSW M/ef, …), which are not serialized
/// yet, so they fall back to the `KvBatch`.
///
/// `table_name` and `table_key` are not in the batch; the caller supplies them
/// (the reference's `table_key` is the table's own `catalog|tbl|…` key).
/// `index_name` is the index the statement created: the batch carries the whole
/// C++ layout, so the last `catalog|idx|` record is any index, not this one.
pub fn create_index_command_from_batch(
    batch: &[(Vec<u8>, Option<Vec<u8>>)],
    db_name: &str,
    table_name: &str,
    table_key: &str,
    index_name: &str,
) -> Option<WalCmd> {
    use storage::wal::index_def::IndexDef;
    if table_key.is_empty() {
        return None;
    }
    // catalog|idx|{db_id}|{table_id}|{index_name}|{ts}; the index id is the value.
    let mut ids: Option<(String, String, String)> = None;
    for (k, v) in batch {
        let Ok(key) = std::str::from_utf8(k) else {
            continue;
        };
        let Some(rest) = key.strip_prefix("catalog|idx|") else {
            continue;
        };
        let parts: Vec<&str> = rest.split('|').collect();
        if parts.len() < 4 || parts[2] != index_name {
            continue;
        }
        let Some(value) = v.as_ref() else { continue };
        ids = Some((
            parts[0].to_string(),
            parts[1].to_string(),
            String::from_utf8_lossy(value).into_owned(),
        ));
    }
    let (db_id, table_id, index_id) = ids?;
    let tag = format!("idx|{db_id}|{table_id}|{index_id}|index_base");
    let mut index_base: Option<IndexDef> = None;
    for (k, v) in batch {
        let Ok(key) = std::str::from_utf8(k) else {
            continue;
        };
        if key != tag {
            continue;
        }
        if let Some(value) = v.as_ref() {
            if let Ok(text) = std::str::from_utf8(value) {
                if let Some(def) = index_def_from_json(text) {
                    index_base = Some(def);
                }
            }
        }
    }
    let index_base = index_base?;
    // The database's name, which the reference's command carries so the replay
    // can resolve the table by name. It comes from the statement: the DDL's
    // catalog writes are incremental, so the batch has no db record and the
    // old lookup here fell back to default_db for every other database.
    Some(WalCmd::CreateIndex {
        db_name: db_name.to_string(),
        db_id,
        table_name: table_name.to_string(),
        table_id,
        index_id,
        index_base,
        segment_index_infos: Vec::new(),
        table_key: table_key.to_string(),
    })
}

/// Detects a `CREATE DATABASE` batch (`catalog|db|{name}|{ts}` → db id) and
/// builds the reference's `WalCmdCreateDatabaseV2`.
pub fn create_database_command_from_batch(
    batch: &[(Vec<u8>, Option<Vec<u8>>)],
    target: &str,
) -> Option<WalCmd> {
    for (k, v) in batch {
        let Ok(key) = std::str::from_utf8(k) else {
            continue;
        };
        if let Some(rest) = key.strip_prefix("catalog|db|") {
            // catalog|db|{name}|{ts}
            let parts: Vec<&str> = rest.split('|').collect();
            if parts.len() >= 2 && parts[0] == target {
                let db_id = v
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                if !db_id.is_empty() {
                    return Some(WalCmd::CreateDatabase {
                        db_name: parts[0].to_string(),
                        db_id,
                        db_comment: String::new(),
                    });
                }
            }
        }
    }
    None
}

/// Detects an `ADD COLUMNS` batch (its new `tbl|col|…` records) and builds the
/// reference's `WalCmdAddColumnsV2`. `base_index` is the table's column count
/// before the ADD, so the appended columns' positions are `base_index..`.
#[allow(clippy::too_many_arguments)] // one argument per piece of the WAL command
pub fn add_columns_command_from_batch(
    batch: &[(Vec<u8>, Option<Vec<u8>>)],
    db_name: &str,
    db_id: &str,
    table_id: &str,
    table_name: &str,
    table_key: &str,
    base_index: u32,
    new_names: &[String],
) -> Option<WalCmd> {
    if table_key.is_empty() {
        return None;
    }
    let mut cols: Vec<(i64, ColumnRecord)> = Vec::new();
    for (k, v) in batch {
        let Ok(key) = std::str::from_utf8(k) else {
            continue;
        };
        if key.starts_with("tbl|col|") {
            if let Some(Some(val)) = v.as_ref().map(Some) {
                if let Ok(text) = std::str::from_utf8(val) {
                    if let Some(rec) = ColumnRecord::from_json(text) {
                        if new_names.iter().any(|n| n == &rec.name()) {
                            cols.push((rec.id(), rec));
                        }
                    }
                }
            }
        }
    }
    if cols.is_empty() {
        return None;
    }
    cols.sort_by_key(|(id, _)| *id);
    let defs: Vec<_> = cols.into_iter().map(|(_, r)| r.to_column_def()).collect();
    // The reference stores the new columns' **1-based** positions
    // (one existing column -> the first added column is index 2).
    let column_idx_list: Vec<u32> = (0..defs.len() as u32).map(|i| base_index + i + 1).collect();
    Some(WalCmd::AddColumns {
        db_name: db_name.to_string(),
        db_id: db_id.to_string(),
        table_name: table_name.to_string(),
        table_id: table_id.to_string(),
        column_idx_list,
        column_defs: defs,
        table_key: table_key.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Replay: a recovered directory is put back the way the reference does - the
// catalog store keeps no RocksDB log, so a committed DDL survives a crash only
// because its typed command is replayed here.
// ---------------------------------------------------------------------------

use crate::engine::Engine;
use catalog::{Catalog, TableMeta};
use common::Result as CommonResult;

/// EmbeddingDataType -> the element names accepted by the catalog's type parser.
fn element_text(t: EmbeddingDataType) -> Option<&'static str> {
    Some(match t {
        EmbeddingDataType::Bit => "bit",
        EmbeddingDataType::Int8 => "int8",
        EmbeddingDataType::Int16 => "int16",
        EmbeddingDataType::Int32 => "int32",
        EmbeddingDataType::Int64 => "int64",
        EmbeddingDataType::Float => "float",
        EmbeddingDataType::Double => "double",
        EmbeddingDataType::UInt8 => "uint8",
        EmbeddingDataType::Float16 => "float16",
        EmbeddingDataType::BFloat16 => "bfloat16",
        EmbeddingDataType::Invalid => return None,
    })
}

/// Renders a DataType as the type text the catalog stores.
///
/// The column record keeps the *structured* type, so the text only has to parse
/// back to the same DataType (catalog::layout::data_type_of_text); it does not
/// have to be the spelling the user typed.
pub fn data_type_text(dt: &DataType) -> Option<String> {
    use LogicalType::*;
    if let Some(text) = plain_data_type_text(dt.logical_type) {
        return Some(text.to_string());
    }
    match dt.logical_type {
        Decimal => match &dt.type_info {
            TypeInfo::Decimal { precision, scale } => Some(format!("DECIMAL({precision},{scale})")),
            _ => None,
        },
        Array => match &dt.type_info {
            TypeInfo::Array(elem) => Some(format!("ARRAY({})", data_type_text(elem)?)),
            _ => None,
        },
        Embedding | Tensor | TensorArray | MultiVector => vector_type_text(dt),
        Sparse => sparse_type_text(dt),
        _ => None,
    }
}

fn plain_data_type_text(logical_type: LogicalType) -> Option<&'static str> {
    use LogicalType::*;
    const NAMES: &[(LogicalType, &str)] = &[
        (Boolean, "BOOLEAN"),
        (TinyInt, "TINYINT"),
        (SmallInt, "SMALLINT"),
        (Integer, "INTEGER"),
        (BigInt, "BIGINT"),
        (HugeInt, "HUGEINT"),
        (Float, "FLOAT"),
        (Double, "DOUBLE"),
        (Float16, "FLOAT16"),
        (BFloat16, "BFLOAT16"),
        (Varchar, "VARCHAR"),
        (Json, "JSON"),
        (Date, "DATE"),
        (Time, "TIME"),
        (DateTime, "DATETIME"),
        (Timestamp, "TIMESTAMP"),
        (Uuid, "UUID"),
    ];
    NAMES
        .iter()
        .find_map(|(candidate, name)| (*candidate == logical_type).then_some(*name))
}

fn vector_type_text(dt: &DataType) -> Option<String> {
    let TypeInfo::Embedding {
        element_type,
        dimension,
    } = &dt.type_info
    else {
        return None;
    };
    let base = match dt.logical_type {
        LogicalType::Embedding => "EMBEDDING",
        LogicalType::Tensor => "TENSOR",
        LogicalType::TensorArray => "TENSORARRAY",
        _ => "MULTIVECTOR",
    };
    Some(format!(
        "{base}({},{dimension})",
        element_text(*element_type)?
    ))
}

fn sparse_type_text(dt: &DataType) -> Option<String> {
    let TypeInfo::Sparse {
        data_type,
        index_type,
        dimension,
        store_type,
    } = &dt.type_info
    else {
        return None;
    };
    let text = format!(
        "SPARSE({},{},{dimension})",
        element_text(*data_type)?,
        element_text(*index_type)?
    );
    if *store_type == SparseStoreType::Sorted {
        return Some(format!("{text} WITH (SORTED)"));
    }
    Some(text)
}

/// A column default, in the .slt text the catalog stores/// A column default, in the .slt text the catalog stores (None = no default,
/// which is also what a NULL literal means).
fn constant_text(c: &ConstantExpr) -> Option<String> {
    match c {
        ConstantExpr::Null => None,
        ConstantExpr::Boolean(b) => Some(if *b { "true" } else { "false" }.to_string()),
        ConstantExpr::Double(d) => Some(format!("{d}")),
        ConstantExpr::Integer(i) => Some(i.to_string()),
        // The stored form is the bare text, not an SQL literal: `TableMeta::
        // defaults` is what `ALTER`/`INSERT` fill a missing cell with, and the
        // live path (the AST's `to_slt_string`) writes it bare. Quoting it here
        // made a replayed directory pad cells with `'default'` (and store that
        // in the column's catalog record).
        ConstantExpr::String(s) => Some(s.clone()),
    }
}

/// Rebuilds the TableMeta a CreateTableV2 command describes.
fn table_meta(db_name: &str, table_id: u64, td: &TableDef) -> Option<TableMeta> {
    let mut meta = TableMeta {
        id: table_id,
        name: format!("{db_name}.{}", td.table_name),
        columns: Vec::new(),
        defaults: Vec::new(),
        not_nulls: Vec::new(),
        types: Vec::new(),
        comments: Vec::new(),
        ids: Vec::new(),
        sparse_stores: Vec::new(),
    };
    for c in &td.columns {
        meta.columns.push(c.name.clone());
        meta.types.push(data_type_text(&c.column_type)?);
        meta.comments
            .push((!c.comment.is_empty()).then(|| c.comment.clone()));
        meta.ids.push(c.id as u64);
        meta.defaults.push(constant_text(&c.default_expr));
        meta.not_nulls
            .push(c.constraints.contains(&ConstraintType::NotNull));
        meta.sparse_stores
            .push(catalog::split_sparse_store_suffix(meta.types.last()?).1);
    }
    Some(meta)
}

fn qualified(db_name: &str, name: &str) -> String {
    format!("{db_name}.{name}")
}

/// Applies one replayed `ALTER INDEX … WITH (…)` to the index record.
///
/// The reference's `AlterIndexByParams` (`new_txn_index_impl.cpp:590`) reads
/// the parameters, and for a compression request replaces the record's
/// `IndexBase` with the same record whose `encode_type` is the requested one:
/// `compress_to_lvq` → `lvq`, `compress_to_rabitq` → `rabitq`. Both are refused
/// when the record is already compressed ("Not implemented"), and the request
/// that names both is rejected by `HnswUtil::ParseOptimizeOptions` before it
/// reaches the WAL - a replayed frame is trusted to be one that committed.
///
/// `lvq_avg` alone does not change the record; it re-trains the in-memory
/// index, and replay rebuilds that from the record's `encode_type` anyway.
fn apply_alter_index(
    catalog: &Catalog,
    table: &str,
    index_name: &str,
    params: &[(String, String)],
) -> CommonResult<()> {
    let want = |name: &str| params.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
    let target = if want("compress_to_rabitq") {
        "rabitq"
    } else if want("compress_to_lvq") {
        "lvq"
    } else {
        // Nothing the record carries changes (`lvq_avg`, or no option at all).
        return Ok(());
    };
    let Some(im) = catalog.index_by_name(table, index_name)? else {
        // The index was dropped by a later frame the replay applied first, or
        // the frame describes an index another one already removed.
        return Ok(());
    };
    if !im.index_type.eq_ignore_ascii_case("HNSW") {
        // The reference's switch only acts on BMP (a rebuild) and HNSW.
        return Ok(());
    }
    let current = im
        .options
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("ENCODE"))
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_else(|| "plain".to_string());
    if current != "plain" {
        // `AlterIndexByParams` logs "Not implemented" and leaves the record.
        return Ok(());
    }
    let Some(db_id) = catalog.database_id_of_name(table.split('.').next().unwrap_or(table))? else {
        return Ok(());
    };
    let Some(meta) = catalog.get_table_by_name(table)? else {
        return Ok(());
    };
    let db_str = db_id.to_string();
    let table_id = meta.id.to_string();
    let key = storage::catalog_format::catalog_index_tag_key(
        &db_str,
        &table_id,
        &im.id.to_string(),
        "index_base",
    );
    let Some(bytes) = catalog.store().get(key.as_bytes())? else {
        return Ok(());
    };
    let Some(mut def) = catalog::value_format::index_def_from_bytes(&bytes) else {
        return Ok(());
    };
    let mut replaced = false;
    for (k, v) in &mut def.extra {
        if k.eq_ignore_ascii_case("encode_type") && matches!(v, Json::Str(_)) {
            *v = Json::Str(target.to_string());
            replaced = true;
        }
    }
    if !replaced {
        return Ok(());
    }
    catalog.store().atomic_batch(&[(
        key.into_bytes(),
        Some(catalog::value_format::index_def_bytes(&def)),
    )])?;
    catalog.invalidate_table_indexes(table);
    Ok(())
}

/// Replays one WAL command into the catalog.
///
/// Row commands (Append/Delete) are skipped: their rows live in the block files
/// and are applied by Engine::apply_replayed_rows in the same recovery pass.
/// Everything else re-creates the catalog records the reference writes inside
/// the command's own transaction - the ids come from the catalog counters, which
/// the checkpoint flushed at the same point the command's transaction saw them,
/// and the commit ts is stamped from the frame.
///
/// **Async**: two of the commands wait - a replayed restore takes the DDL turn,
/// and an index publish waits for its chunk write. `Engine::open_async` drives
/// this through `TxnManager::replay_commands`; the synchronous `open`
/// bridges that one call, so no `block_on` remains at this level.
pub async fn replay_async(engine: &Engine, cmd: &WalCmd, commit_ts: u64) -> CommonResult<()> {
    let catalog = engine.catalog();
    if replay_restore(engine, cmd).await? {
        return Ok(());
    }
    let Some(mut batch) = replay_command_batch(engine, &catalog, cmd, commit_ts).await? else {
        return Ok(());
    };
    Catalog::restamp(&mut batch, commit_ts);
    catalog.store().atomic_batch(&batch)?;
    replay_publish_create_index(engine, &catalog, cmd, commit_ts).await?;
    Ok(())
}

type ReplayBatch = Vec<(Vec<u8>, Option<Vec<u8>>)>;

async fn replay_command_batch(
    engine: &Engine,
    catalog: &Catalog,
    cmd: &WalCmd,
    commit_ts: u64,
) -> CommonResult<Option<ReplayBatch>> {
    let batch = match cmd {
        WalCmd::CreateTable {
            db_name,
            db_id,
            table_id,
            table_def,
        } => replay_create_table(catalog, db_name, db_id, table_id, table_def)?,
        WalCmd::DumpIndex {
            db_name,
            db_id,
            table_id,
            index_id,
            segment_id,
            chunk_infos,
            ..
        } => replay_dump_index(
            catalog,
            db_name,
            db_id,
            table_id,
            index_id,
            *segment_id,
            chunk_infos,
            commit_ts,
        )?,
        WalCmd::Import {
            db_id,
            table_id,
            segment_info,
            ..
        } => replay_import(catalog, db_id, table_id, segment_info, commit_ts)?,
        WalCmd::Compact {
            db_id,
            table_id,
            index_ids,
            new_segment_infos,
            deprecated_segment_ids,
            ..
        } => replay_compact(
            catalog,
            db_id,
            table_id,
            index_ids,
            new_segment_infos,
            deprecated_segment_ids,
            commit_ts,
        )?,
        WalCmd::AddColumns {
            db_name,
            db_id,
            table_name,
            column_defs,
            ..
        } => {
            replay_add_columns(
                engine,
                catalog,
                db_name,
                db_id,
                table_name,
                column_defs,
                commit_ts,
            )
            .await?
        }
        _ => {
            catalog
                .capture(|| replay_catalog_cmd(engine, catalog, cmd))?
                .1
        }
    };
    Ok((!batch.is_empty()).then_some(batch))
}

fn replay_create_table(
    catalog: &Catalog,
    db_name: &str,
    db_id: &str,
    table_id: &str,
    table_def: &storage::wal::ddl_def::TableDef,
) -> CommonResult<ReplayBatch> {
    let Ok(id) = table_id.parse::<u64>() else {
        return Ok(Vec::new());
    };
    let Some(meta) = table_meta(db_name, id, table_def) else {
        return Ok(Vec::new());
    };
    if catalog.get_table_by_name(&meta.name)?.is_some() {
        return Ok(Vec::new());
    }
    let db = db_id
        .parse::<u64>()
        .map_err(|_| common::Error::Invalid(format!("replay: bad database id '{db_id}'")))?;
    catalog::layout::stage_new_table(db, &meta, id + 1)
}

#[allow(clippy::too_many_arguments)]
fn replay_dump_index(
    catalog: &Catalog,
    _db_name: &str,
    db_id: &str,
    table_id: &str,
    index_id: &str,
    segment_id: u32,
    chunk_infos: &[storage::WalChunkIndexInfo],
    commit_ts: u64,
) -> CommonResult<ReplayBatch> {
    // A dump names the chunk records of one index segment; the reference
    // writes them inside the dump transaction, so the frame's commit ts is
    // the value of every idx_chunk|...|{chunk_id} record it creates.
    let Some(index_id) = index_id.parse::<u64>().ok() else {
        return Ok(Vec::new());
    };
    let chunks: Vec<catalog::layout::IndexChunk> = chunk_infos
        .iter()
        .filter(|c| c.deprecate_ts == u64::MAX)
        .map(|c| catalog::layout::IndexChunk {
            chunk_id: c.chunk_id,
            base_name: c.base_name.clone(),
            base_row_id: c.base_row_id.to_u64(),
            row_count: u64::from(c.row_count),
            term_count: u64::from(c.term_count),
            index_size: u64::from(c.index_size),
            commit_ts,
        })
        .collect();
    if chunks.is_empty() {
        return Ok(Vec::new());
    }
    catalog.publish_index_segments(
        &catalog::layout::SegmentSet {
            db_id: db_id.to_string(),
            table_id: table_id.to_string(),
            segments: Vec::new(),
        },
        &[catalog::layout::IndexSegment {
            index_id,
            segment_id,
            chunks,
        }],
    )?;
    Ok(Vec::new())
}

fn replay_import(
    catalog: &Catalog,
    db_id: &str,
    table_id: &str,
    segment_info: &storage::WalSegmentInfo,
    commit_ts: u64,
) -> CommonResult<ReplayBatch> {
    // An import fills a segment and seals it: its block files are on disk,
    // the catalog records that name them are not (the store is log-less).
    let set = catalog::layout::SegmentSet {
        db_id: db_id.to_string(),
        table_id: table_id.to_string(),
        segments: vec![catalog::layout::SegmentRecord {
            segment_id: segment_info.segment_id,
            create_ts: commit_ts,
            first_delete_ts: catalog::layout::UNCOMMIT_TS,
            blocks: segment_info
                .block_infos
                .iter()
                .map(|b| catalog::layout::BlockRecord {
                    block_id: b.block_id,
                    commit_ts,
                })
                .collect(),
        }],
    };
    publish_segments_merged(catalog, &set)?;
    Ok(Vec::new())
}

#[allow(clippy::too_many_arguments)]
fn replay_compact(
    catalog: &Catalog,
    db_id: &str,
    table_id: &str,
    index_ids: &[String],
    new_segment_infos: &[storage::WalSegmentInfo],
    deprecated_segment_ids: &[u32],
    commit_ts: u64,
) -> CommonResult<ReplayBatch> {
    // A compaction moves the rows into a new segment and deprecates the
    // sources. Both halves are catalog records: the merged segment's
    // catalog|seg|/catalog|blk| layer (its block files are already on disk)
    // and one drop|seg| marker per source, whose ts is the compaction's.
    let set = catalog::layout::SegmentSet {
        db_id: db_id.to_string(),
        table_id: table_id.to_string(),
        segments: new_segment_infos
            .iter()
            .map(|s| catalog::layout::SegmentRecord {
                segment_id: s.segment_id,
                create_ts: commit_ts,
                first_delete_ts: catalog::layout::UNCOMMIT_TS,
                blocks: s
                    .block_infos
                    .iter()
                    .map(|b| catalog::layout::BlockRecord {
                        block_id: b.block_id,
                        commit_ts,
                    })
                    .collect(),
            })
            .collect(),
    };
    if !set.segments.is_empty() {
        publish_segments_merged(catalog, &set)?;
    }
    if !deprecated_segment_ids.is_empty() {
        let ids: Vec<u64> = index_ids.iter().filter_map(|i| i.parse().ok()).collect();
        catalog.drop_segments(&set, &ids, deprecated_segment_ids, commit_ts)?;
    }
    Ok(Vec::new())
}

#[allow(clippy::too_many_arguments)]
async fn replay_add_columns(
    engine: &Engine,
    catalog: &Catalog,
    db_name: &str,
    db_id: &str,
    table_name: &str,
    column_defs: &[storage::wal::ddl_def::ColumnDef],
    commit_ts: u64,
) -> CommonResult<ReplayBatch> {
    // `ADD COLUMNS`: the statement wrote the appended columns' `tbl|col|`
    // records inside its own transaction, and the schema a reader rebuilds
    // comes from those records (`layout::read_columns`), not from the native
    // table record. A replay that skipped them lost every added column the
    // next time the directory was opened.
    let full = qualified(db_name, table_name);
    let Some(mut meta) = catalog.get_table_by_name(&full)? else {
        return Ok(Vec::new());
    };
    let first = append_replayed_columns(&mut meta, column_defs);
    let db = db_id
        .parse::<u64>()
        .map_err(|_| common::Error::Invalid(format!("replay: bad database id '{db_id}'")))?;
    let Some(first) = first else {
        return Ok(Vec::new()); // every column is already there
    };
    // Read before the records land: the bitmap coverage comes from the
    // append journal, derived from the block files under the schema
    // they still have.
    let blocks = engine.add_column_blocks(&full);
    let mut batch = catalog::layout::stage_added_columns(db, &meta, first)?;
    Catalog::restamp(&mut batch, commit_ts);
    catalog.store().atomic_batch(&batch)?;
    // These records bypass the catalog's own writers, so drop the table
    // cache: the next frame - and the checkpoint that publishes the
    // layout - has to see the new columns.
    catalog.invalidate_tables();
    // `PrepareCommitAddColumns` also fills the new column in every
    // existing block (`AddColumnsData`), so a crash between the
    // catalog commit and the file write is repaired by the replay.
    engine.add_column_files_async(&full, first, &blocks).await?;
    // Rows the replay put in the append buffer are not in a block yet;
    // they get the default cell the schema now has (the mirror writes
    // it when the block is).
    let added: Vec<Value> = (first..meta.columns.len())
        .map(|i| crate::engine::state::default_value_at(&meta.defaults, i))
        .collect();
    // Keyed by the ids the replayed DDL created, not by position.
    let added_ids: Vec<u64> = meta.ids.iter().copied().skip(first).collect();
    engine.patch_buffered_add_columns(&full, &added_ids, &added);
    Ok(Vec::new())
}

fn append_replayed_columns(
    meta: &mut TableMeta,
    column_defs: &[storage::wal::ddl_def::ColumnDef],
) -> Option<usize> {
    let mut first: Option<usize> = None;
    for def in column_defs {
        // Already replayed once: the entry sits above the frame's floor
        // but its records are in the SST (see the drop arms below).
        if meta.ids.contains(&(def.id as u64)) {
            continue;
        }
        let Some(type_text) = data_type_text(&def.column_type) else {
            continue;
        };
        first.get_or_insert(meta.columns.len());
        meta.ids.push(def.id as u64);
        meta.columns.push(def.name.clone());
        meta.types.push(type_text);
        meta.defaults.push(constant_text(&def.default_expr));
        meta.not_nulls.push(
            def.constraints
                .contains(&storage::wal::ddl_def::ConstraintType::NotNull),
        );
        meta.comments.push(if def.comment.is_empty() {
            None
        } else {
            Some(def.comment.clone())
        });
        meta.sparse_stores.push(None);
    }
    first
}

async fn replay_restore(engine: &Engine, cmd: &WalCmd) -> CommonResult<bool> {
    match cmd {
        WalCmd::RestoreTableSnapshot { snapshot_name, .. } => {
            let _ = engine.apply_table_snapshot(snapshot_name, true).await;
            Ok(true)
        }
        WalCmd::RestoreDatabaseSnapshot { snapshot_name, .. } => {
            let _ = engine.apply_database_snapshot(snapshot_name, true).await;
            Ok(true)
        }
        WalCmd::RestoreSystemSnapshot { snapshot_name, .. } => {
            let _ = engine.apply_system_snapshot(snapshot_name, true).await;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn index_def_base(def: &storage::wal::index_def::IndexDef) -> &storage::wal::index_def::IndexBase {
    use storage::wal::index_def::IndexDef;
    match def {
        IndexDef::Secondary { base, .. }
        | IndexDef::FullText { base, .. }
        | IndexDef::Bmp { base, .. }
        | IndexDef::Hnsw { base, .. }
        | IndexDef::Emvb { base, .. }
        | IndexDef::Plaid { base, .. }
        | IndexDef::Smve { base, .. }
        | IndexDef::Ivf { base, .. } => base,
    }
}

fn replay_catalog_cmd(engine: &Engine, catalog: &Catalog, cmd: &WalCmd) -> CommonResult<()> {
    match cmd {
        WalCmd::CreateDatabase { db_name, .. } => catalog.create_database(db_name, true),
        WalCmd::DropDatabase { db_name, .. } => replay_drop_database(catalog, db_name),
        // A DDL that is already in the store must not fail the open.
        // The frame's floor is the *completed-commit* clock, while the
        // checkpoint flushes the store at the end, so a commit that
        // landed while the mirror ran is durable but sits above the
        // floor and is replayed once more. The reference re-applies
        // the recorded KV batch and is idempotent for that reason;
        // these arms recompute the layout, so they have to tolerate
        // the change they are about to make already being there.
        WalCmd::DropTable {
            db_name,
            table_name,
            ..
        } => replay_drop_table(catalog, db_name, table_name),
        WalCmd::RenameTable {
            db_name,
            table_name,
            new_table_name,
            ..
        } => replay_rename_table(catalog, db_name, table_name, new_table_name),
        WalCmd::DropColumns {
            db_name,
            table_name,
            column_names,
            column_ids,
            ..
        } => replay_drop_columns(
            engine,
            catalog,
            db_name,
            table_name,
            column_names,
            column_ids,
        ),
        WalCmd::DropIndex {
            db_name,
            db_id,
            table_name,
            index_name,
            ..
        } => replay_drop_index(catalog, db_name, db_id, table_name, index_name),
        WalCmd::CreateIndex {
            db_name,
            table_name,
            index_base,
            ..
        } => replay_create_index(catalog, db_name, table_name, index_base),
        WalCmd::Append { .. } | WalCmd::Delete { .. } => Ok(()),
        // `ALTER INDEX … WITH (…)` rewrites the index record's own
        // options. The reference applies the parameters to the
        // segment indexes and, for a compression request, replaces
        // the record's `IndexBase` (`AlterIndexByParams`,
        // `new_txn_index_impl.cpp:590`). Replaying it as "nothing
        // to do" left an index re-optimised after the last
        // checkpoint with its old configuration. `AlterInfo` has no
        // payload at all, so it really is a no-op.
        WalCmd::AlterIndex {
            db_name,
            table_name,
            index_name,
            params,
            ..
        } => apply_alter_index(catalog, &qualified(db_name, table_name), index_name, params),
        WalCmd::AlterInfo => Ok(()),
        _ => Ok(()),
    }
}

fn replay_drop_database(catalog: &Catalog, db_name: &str) -> CommonResult<()> {
    catalog.drop_database(db_name, true).map(|_| ())
}

fn replay_drop_table(catalog: &Catalog, db_name: &str, table_name: &str) -> CommonResult<()> {
    let full = qualified(db_name, table_name);
    if catalog.get_table_by_name(&full)?.is_some() {
        let _ = catalog.drop_table(&full)?;
    }
    Ok(())
}

fn replay_rename_table(
    catalog: &Catalog,
    db_name: &str,
    table_name: &str,
    new_table_name: &str,
) -> CommonResult<()> {
    let (from, to) = (
        qualified(db_name, table_name),
        qualified(db_name, new_table_name),
    );
    // Renamed already: the source is gone and the target
    // holds the table.
    if catalog.get_table_by_name(&from)?.is_some() && catalog.get_table_by_name(&to)?.is_none() {
        catalog.rename_table(&from, &to)?;
    }
    Ok(())
}

fn replay_drop_columns(
    engine: &Engine,
    catalog: &Catalog,
    db_name: &str,
    table_name: &str,
    column_names: &[String],
    column_ids: &[u32],
) -> CommonResult<()> {
    let full = qualified(db_name, table_name);
    let blocks: Vec<(u32, u16)> = engine
        .visible_block_ids(&full)
        .into_iter()
        .map(|b| (b.segment_id, b.block_id))
        .collect();
    for (at, column) in column_names.iter().enumerate() {
        let Some(meta) = catalog.get_table_by_name(&full)? else {
            return Ok(());
        };
        // Only the column this frame dropped: the name may
        // have been added again afterwards, under a new id,
        // and dropping that one would lose a live column.
        let Some(position) = meta.columns.iter().position(|c| c == column) else {
            continue; // dropped already
        };
        if let Some(id) = column_ids.get(at) {
            if meta.ids.get(position).copied() != Some(u64::from(*id)) {
                continue; // re-added under a new id
            }
        }
        catalog.drop_column(&full, column, &blocks)?;
    }
    Ok(())
}

fn replay_drop_index(
    catalog: &Catalog,
    db_name: &str,
    db_id: &str,
    table_name: &str,
    index_name: &str,
) -> CommonResult<()> {
    // The same call the statement makes: a marker, not a
    // delete. Dropping the record outright left the
    // index directory with nothing for Cleanup to find it
    // by after a crash (the marker had not reached an
    // SST), so the files stayed for ever. Only the
    // entry's table: another table's index of the same
    // name was not part of the statement.
    //
    // The database comes from the entry's id, as in
    // `NewTxn::ReplayDropIndex`: older builds wrote
    // `default_db` as every table's database name. The
    // table comes from its name, as the other arms do: a
    // replayed restore re-creates a table under a new id.
    //
    // Upgrade caveat: earlier builds dropped by name across
    // every table but logged only one record of that name
    // (sometimes a stale one), while this replay drops only
    // on the table the entry names. An unreplayed
    // `DROP INDEX` WAL entry written by an earlier build can
    // therefore bring back an index that build had dropped;
    // open the directory once (replay and checkpoint) with
    // the earlier build before upgrading to avoid it.
    let db = match db_id.parse::<u64>() {
        Ok(id) => catalog.database_name_of_id(id)?,
        Err(_) => None,
    }
    .unwrap_or_else(|| db_name.to_owned());
    let _ = catalog.drop_index(&qualified(&db, table_name), index_name)?;
    Ok(())
}

fn replay_create_index(
    catalog: &Catalog,
    db_name: &str,
    table_name: &str,
    index_base: &storage::wal::index_def::IndexDef,
) -> CommonResult<()> {
    let full = qualified(db_name, table_name);
    let base = index_def_base(index_base);
    if catalog.index_by_name(&full, &base.index_name)?.is_none() {
        let column = base.column_names.first().cloned().unwrap_or_default();
        catalog.create_index_typed(
            &base.index_name,
            &full,
            &column,
            index_type_text(base.index_type),
            &index_options(index_base),
        )?;
    }
    Ok(())
}

async fn replay_publish_create_index(
    engine: &Engine,
    catalog: &Catalog,
    cmd: &WalCmd,
    commit_ts: u64,
) -> CommonResult<()> {
    let WalCmd::CreateIndex {
        db_name,
        table_name,
        index_base,
        ..
    } = cmd
    else {
        return Ok(());
    };
    let full = qualified(db_name, table_name);
    let name = index_def_base(index_base).index_name.clone();
    if !engine
        .block_segment_row_counts(&engine.table_key(&full))
        .is_empty()
    {
        if let Ok(Some(meta)) = catalog.get_table_by_name(&full) {
            // Awaited like every other step of the replay: the publish's
            // suspension point is the PLAID chunk write, and the replay is
            // a future of its own now (`replay_commands`), so there is
            // nothing to park.
            let _ = engine
                .publish_index_chunks(&full, meta.id, (name.as_str(), commit_ts))
                .await;
        }
    }
    Ok(())
}

pub(crate) fn index_type_text(t: storage::wal::index_def::IndexType) -> &'static str {
    use storage::wal::index_def::IndexType;
    match t {
        IndexType::Hnsw => "HNSW",
        IndexType::FullText => "FULLTEXT",
        IndexType::Bmp => "BMP",
        IndexType::Ivf => "IVF",
        IndexType::Emvb => "EMVB",
        IndexType::Plaid => "PLAID",
        IndexType::Smve => "SMVE",
        IndexType::DiskAnn => "DISKANN",
        IndexType::Secondary | IndexType::SecondaryFunctional | IndexType::Invalid => "SECONDARY",
    }
}

/// The WITH options the create path passed, rebuilt from the typed definition.
///
/// The catalog record is derived from these (`layout::index_def_for`), so they
/// only have to name the same values: the option lookup is case-insensitive and
/// trims quotes.
fn index_options(def: &storage::wal::index_def::IndexDef) -> Vec<(String, String)> {
    use storage::wal::index_def::{HnswBuildType, HnswEncodeType, IndexDef, MetricType};
    let pair = |k: &str, v: String| (k.to_string(), v);
    match def {
        IndexDef::Hnsw {
            m,
            ef_construction,
            block_size,
            metric_type,
            encode_type,
            build_type,
            lsg,
            ..
        } => {
            let mut options = vec![
                pair("M", m.to_string()),
                pair("EF_CONSTRUCTION", ef_construction.to_string()),
                pair("BLOCK_SIZE", block_size.to_string()),
                pair(
                    "METRIC",
                    match metric_type {
                        MetricType::Cosine => "cosine",
                        MetricType::InnerProduct => "ip",
                        _ => "l2",
                    }
                    .to_string(),
                ),
                pair(
                    "ENCODE",
                    match encode_type {
                        HnswEncodeType::Lvq => "lvq",
                        HnswEncodeType::Rabitq => "rabitq",
                        _ => "plain",
                    }
                    .to_string(),
                ),
                pair(
                    "BUILD_TYPE",
                    match build_type {
                        HnswBuildType::Lsg => "lsg",
                        _ => "plain",
                    }
                    .to_string(),
                ),
            ];
            // The record's `lsg_config` text is what the catalogue keeps too, so
            // replay stores the same spelling the statement would have.
            if let Some(config) = lsg {
                options.push(pair("LSG_CONFIG", config.to_string()));
            }
            options
        }
        IndexDef::FullText { analyzer, .. } => vec![pair("ANALYZER", analyzer.clone())],
        IndexDef::Bmp { block_size, .. } => vec![pair("BLOCK_SIZE", block_size.to_string())],
        IndexDef::Emvb {
            residual_pq_subspace_num,
            residual_pq_subspace_bits,
            ..
        } => vec![
            pair("PQ_SUBSPACE_NUM", residual_pq_subspace_num.to_string()),
            pair("PQ_SUBSPACE_BITS", residual_pq_subspace_bits.to_string()),
        ],
        _ => Vec::new(),
    }
}

/// Publishes `incoming` on top of the table's current segment layer.
///
/// `layout::write_segments` rebuilds the layer from an empty state (that is what
/// a checkpoint wants), so replaying one command's segment on its own would drop
/// every other segment of the table. Merge first: a segment the command names
/// replaces its record, the rest stay as they are.
pub(crate) fn publish_segments_merged(
    catalog: &Catalog,
    incoming: &catalog::layout::SegmentSet,
) -> CommonResult<()> {
    let mut layer = catalog::layout::read_segments(catalog.store().as_ref())?;
    let set = match layer
        .iter_mut()
        .find(|s| s.db_id == incoming.db_id && s.table_id == incoming.table_id)
    {
        Some(set) => set,
        None => {
            layer.push(incoming.clone());
            layer.last_mut().unwrap()
        }
    };
    for seg in &incoming.segments {
        match set
            .segments
            .iter_mut()
            .find(|s| s.segment_id == seg.segment_id)
        {
            // An import appends to the segment it targets, and its command
            // names only the blocks **it** wrote. Replacing the record
            // dropped the earlier batches: the 100k-row import suite imports
            // in slices into one segment, and after a replay only the last
            // slice's rows were visible (measured: half the rows gone).
            Some(slot) => {
                for block in &seg.blocks {
                    if !slot.blocks.iter().any(|b| b.block_id == block.block_id) {
                        slot.blocks.push(block.clone());
                    }
                }
                slot.blocks.sort_by_key(|b| b.block_id);
            }
            None => set.segments.push(seg.clone()),
        }
    }
    catalog.publish_segments(set).map(|_| ())
}

#[cfg(test)]
#[path = "wal_bridge_tests_ut.rs"]
mod tests;
