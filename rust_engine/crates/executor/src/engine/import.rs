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

//! `COPY ... FROM ...`: one entry point per format, mirroring the
//! reference's `PhysicalImport::NewImport<FORMAT>` (one method per format in
//! `physical_import_impl.cpp`).

use super::*;

/// Enumerate canonical import or segment directories left by interrupted COPY.
async fn numbered_directories(root: &std::path::Path, prefix: &str) -> Result<Vec<u64>> {
    let mut entries = match tokio::fs::read_dir(root).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::io(root, err)),
    };
    let mut ids = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|e| Error::io(root, e))? {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix(prefix))
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        if name == format!("{prefix}{id}").as_str()
            && entry
                .file_type()
                .await
                .map_err(|e| Error::io(root, e))?
                .is_dir()
        {
            ids.push(id);
        }
    }
    Ok(ids)
}

type SegmentKey = (u64, u64, u32);

/// A commit stamp is evidence only for the segment that the command created.
/// A crash before WAL append can leave the same stamp available to a later writer.
#[derive(Default)]
pub(super) struct BlockStamps {
    oldest: Option<u64>,
    mirrored: std::collections::HashSet<(SegmentKey, u64)>,
    creations: HashMap<SegmentKey, u64>,
}

impl BlockStamps {
    pub(super) fn record(&mut self, cmd: &storage::WalCmd, ts: u64) {
        self.oldest = Some(self.oldest.map_or(ts, |oldest| oldest.min(ts)));
        let mut record = |db: &str, table: &str, segment, first: bool| {
            let (Ok(db), Ok(table)) = (db.parse(), table.parse()) else {
                return;
            };
            let key = (db, table, segment);
            if first {
                self.creations.insert(key, ts);
            }
            if !matches!(cmd, storage::WalCmd::Import { .. }) {
                self.mirrored.insert((key, ts));
            }
        };
        match cmd {
            storage::WalCmd::Import {
                db_id,
                table_id,
                segment_info,
                ..
            } => {
                record(db_id, table_id, segment_info.segment_id, true);
            }
            storage::WalCmd::Append {
                db_id,
                table_id,
                row_ranges,
                ..
            } => {
                for (row, _) in row_ranges {
                    record(db_id, table_id, row.segment_id, row.segment_offset == 0);
                }
            }
            storage::WalCmd::Compact {
                db_id,
                table_id,
                new_segment_infos,
                ..
            } => {
                for info in new_segment_infos {
                    record(db_id, table_id, info.segment_id, true);
                }
            }
            _ => {}
        }
    }

    pub(super) fn mirrored(&self, id: storage::format::BlockId, ts: u64) -> bool {
        self.oldest.is_none_or(|oldest| ts < oldest)
            || self
                .mirrored
                .contains(&((id.db_id, id.table_id, id.segment_id), ts))
    }
}

/// Freeze the evidence from the first open. Later checkpoints can cover
/// unrelated writes and cleanup may prune the original COPY frame.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CopyEvidence {
    checkpoint: u64,
    creation: Option<u64>,
}

impl CopyEvidence {
    fn covers(self, ts: u64) -> bool {
        ts <= self.checkpoint || self.creation == Some(ts)
    }

    async fn read(path: &Path) -> Result<HashMap<SegmentKey, Self>> {
        let contents = match tokio::fs::read_to_string(path).await {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(err) => return Err(Error::io(path, err)),
        };
        let invalid = || Error::Storage(format!("invalid COPY recovery file {}", path.display()));
        let (header, body) = contents.split_once('\n').ok_or_else(invalid)?;
        if header != format!("COPY1 {:08x}", storage::crc32_ieee(body.as_bytes())) {
            return Err(invalid());
        }
        parse_copy_evidence_records(body, &invalid)
    }

    async fn save(path: PathBuf, records: HashMap<SegmentKey, Self>) -> Result<()> {
        // Publish atomically before the startup checkpoint. The WAL directory
        // is independent of the staging tree that may be inaccessible.
        crate::scheduler::scheduler()
            .spawn_blocking(move || {
                let mut contents = String::new();
                for ((db, table, id), evidence) in records {
                    let creation = evidence.creation.unwrap_or_default();
                    contents.push_str(&format!(
                        "{db} {table} {id} {} {creation}\n",
                        evidence.checkpoint
                    ));
                }
                let checksum = storage::crc32_ieee(contents.as_bytes());
                let header = format!("COPY1 {checksum:08x}\n");
                storage::format::publish_parts(&path, &[header.as_bytes(), contents.as_bytes()])
                    .map_err(|err| Error::io(&path, err))
            })
            .await
    }
}

fn csr_row_literal(
    bytes: &[u8],
    row: usize,
    offsets_at: usize,
    indices_at: usize,
    values_at: usize,
    nnz: usize,
) -> Result<Literal> {
    let start = i64::from_le_bytes(
        bytes[offsets_at + row * 8..offsets_at + row * 8 + 8]
            .try_into()
            .unwrap(),
    );
    let end = i64::from_le_bytes(
        bytes[offsets_at + (row + 1) * 8..offsets_at + (row + 1) * 8 + 8]
            .try_into()
            .unwrap(),
    );
    if start < 0 || end < start || end as usize > nnz {
        return Err(Error::Invalid(
            "import: the csr row offsets are invalid".into(),
        ));
    }
    let mut parts = Vec::with_capacity((end - start) as usize);
    for at in start as usize..end as usize {
        let index = i32::from_le_bytes(
            bytes[indices_at + at * 4..indices_at + at * 4 + 4]
                .try_into()
                .unwrap(),
        );
        let value = f32::from_le_bytes(
            bytes[values_at + at * 4..values_at + at * 4 + 4]
                .try_into()
                .unwrap(),
        );
        // Six decimals, like the reference's `SparseT::ToString`: the
        // stored text is what a `SELECT` prints, and rounding here is
        // the same rounding `%.6f` applies to the f32 value.
        parts.push(format!("{index}:{value:.6}"));
    }
    Ok(Literal::Str(format!("[{}]", parts.join(","))))
}

fn json_row_cells(
    schema: &[String],
    types: &[String],
    defaults: &[Option<String>],
    fields: &[(String, expression::json::Json)],
) -> Vec<Literal> {
    use expression::json::Json;
    let mut cells: Vec<Literal> = Vec::with_capacity(schema.len());
    for (i, name) in schema.iter().enumerate() {
        let ty = types.get(i).cloned().unwrap_or_default();
        let value = fields.iter().find(|(k, _)| k == name).map(|(_, v)| v);
        let cell = match value {
            Some(Json::Obj(pairs)) if is_sparse_type(&ty) => json_sparse_obj_literal(pairs),
            Some(Json::Arr(items)) if is_sparse_type(&ty) => json_sparse_arr_literal(items),
            // an absent / null field takes the column default
            Some(Json::Null) | None => defaults
                .get(i)
                .and_then(|d| d.as_deref())
                .map(default_literal)
                .unwrap_or(Literal::Null),
            Some(other) => Literal::Str(json_null_text(&ty, json_scalar_text(other))),
        };
        cells.push(cell);
    }
    cells
}

fn json_sparse_obj_literal(pairs: &[(String, expression::json::Json)]) -> Literal {
    use expression::json::Json;
    let mut ps: Vec<(i64, f64)> = pairs
        .iter()
        .filter_map(|(k, v)| {
            let idx = k.trim().parse::<i64>().ok()?;
            let val = match v {
                Json::Int(x) => *x as f64,
                Json::Float(x) => *x,
                _ => return None,
            };
            Some((idx, val))
        })
        .collect();
    ps.sort_by_key(|(i, _)| *i);
    let body: Vec<String> = ps.iter().map(|(i, v)| format!("{i}:{v:.6}")).collect();
    Literal::Str(format!("[{}]", body.join(",")))
}

fn json_sparse_arr_literal(items: &[expression::json::Json]) -> Literal {
    use expression::json::Json;
    let idx: Vec<String> = items
        .iter()
        .filter_map(|x| match x {
            Json::Int(i) => Some(i.to_string()),
            Json::Float(f) => Some((*f as i64).to_string()),
            _ => None,
        })
        .collect();
    Literal::Str(format!("[{}]", idx.join(",")))
}

fn validate_json_row_cells(cells: &[Literal], types: &[String]) -> Result<()> {
    // validate each typed cell (sparse range, tensor dimension)
    for (i, cell) in cells.iter().enumerate() {
        if let Some(ty) = types.get(i) {
            validate_insert_value(ty, cell.to_slt_string().trim())?;
        }
    }
    Ok(())
}

fn validate_parquet_schema(file_schema: &arrow_schema::Schema, types: &[String]) -> Result<()> {
    if file_schema.fields().len() != types.len() {
        return Err(Error::Invalid(format!(
            "import: the file has {} columns but the table has {}",
            file_schema.fields().len(),
            types.len()
        )));
    }
    for (field, ty) in file_schema.fields().iter().zip(types.iter()) {
        if !parquet_type_matches(field.data_type(), ty) {
            return Err(Error::Invalid(format!(
                "import: column '{}' is {} in the file but '{ty}' in the table",
                field.name(),
                field.data_type()
            )));
        }
    }
    Ok(())
}

fn check_csv_header(fields: &[String], types_for_scan: &[String]) -> Result<()> {
    // The reference requires the header to have exactly the
    // table's column count and then drops it without counting
    // it as a row. Its cell-by-cell name comparison is
    // inverted (`!strcmp` aborts on *equal* names) under a
    // comment that says the names are not checked; that is a
    // bug, so only the count is enforced here.
    if fields.len() != types_for_scan.len() {
        return Err(Error::Invalid(format!(
            "import: the header has {} columns but the table has {}",
            fields.len(),
            types_for_scan.len()
        )));
    }
    Ok(())
}

/// The text `null` in a JSON column is JSON null in any case, as the reference
/// reads it.
fn json_null_text(ty: &str, mut text: String) -> String {
    if super::types::is_json_type(ty) && text.trim().eq_ignore_ascii_case("null") {
        text.make_ascii_lowercase();
    }
    text
}

fn prepare_csv_cells(
    fields: Vec<String>,
    types_for_scan: &[String],
    defaults: &[Option<String>],
    not_nulls: &[bool],
) -> Result<Vec<Literal>> {
    if fields.len() > types_for_scan.len() {
        return Err(Error::Invalid(format!(
            "import: the file has {} columns but the table has {}",
            fields.len(),
            types_for_scan.len()
        )));
    }
    let mut literals = Vec::with_capacity(fields.len());
    for (i, field) in fields.into_iter().enumerate() {
        // A text cell keeps the file's bytes (the reference stores the
        // raw `string_view`), so only a parsed type is trimmed. One
        // allocation per cell, not two: `normalize_csv_cell_cow` hands the
        // field back unchanged for the plain numeric/text cells that
        // make up most of a `COPY`.
        let ty = types_for_scan.get(i);
        let trim = ty.is_none_or(|t| !super::types::is_text_type(t));
        let normalize_vector = trim && ty.is_none_or(|t| !super::types::is_json_type(t));
        let left_out = field.is_empty();
        let mut c = match super::state::normalize_csv_cell_cow(&field, trim, normalize_vector) {
            std::borrow::Cow::Borrowed(_) => field,
            std::borrow::Cow::Owned(o) => o,
        };
        if c.is_empty() {
            let is_null = match defaults.get(i).and_then(|d| d.as_deref()) {
                // The catalog keeps `DEFAULT NULL` as text; as a string cell
                // it would be stored as the word.
                Some(d) if matches!(default_literal(d), Literal::Null) => true,
                Some(d) => {
                    c = d.to_string();
                    false
                }
                // Without a default a nullable column takes NULL, as in the
                // reference. An empty text cell stays an empty string.
                None => {
                    left_out
                        && !not_nulls.get(i).copied().unwrap_or(false)
                        && types_for_scan
                            .get(i)
                            .is_some_and(|t| !super::types::is_text_type(t))
                }
            };
            if is_null {
                literals.push(Literal::Null);
                continue;
            }
        }
        if let Some(t) = types_for_scan.get(i) {
            validate_insert_value(t, c.trim()).map_err(|e| match e {
                Error::Invalid(m) if m.starts_with("parser:") => Error::Invalid(m),
                other => Error::Invalid(format!("import: {other}")),
            })?;
            // `AppendByStringView` reads an integer cell with
            // `std::from_chars` into the column's own type. An
            // out-of-range cell consumes every digit, so the
            // reference's `ptr != end` check passes and the value
            // keeps its initial 0 - it is neither an error nor a
            // wrapped value.
            if let Some(zeroed) = zero_out_of_range_int(t, &c) {
                c = zeroed;
            }
            c = json_null_text(t, c);
        }
        literals.push(Literal::Str(c));
    }
    Ok(literals)
}

fn parse_copy_evidence_records(
    body: &str,
    invalid: &impl Fn() -> Error,
) -> Result<HashMap<SegmentKey, CopyEvidence>> {
    let mut records = HashMap::new();
    for line in body.lines() {
        let (key, evidence) = parse_copy_evidence_line(line, invalid)?;
        if records.insert(key, evidence).is_some() {
            return Err(invalid());
        }
    }
    Ok(records)
}

fn parse_copy_evidence_line(
    line: &str,
    invalid: &impl Fn() -> Error,
) -> Result<(SegmentKey, CopyEvidence)> {
    let mut fields = line.split_ascii_whitespace();
    let mut number = || {
        fields
            .next()
            .and_then(|field| field.parse::<u64>().ok())
            .ok_or_else(invalid)
    };
    let key = (
        number()?,
        number()?,
        u32::try_from(number()?).map_err(|_| invalid())?,
    );
    let checkpoint = number()?;
    let creation = match number()? {
        0 => None,
        ts => Some(ts),
    };
    let evidence = CopyEvidence {
        checkpoint,
        creation,
    };
    if fields.next().is_some() {
        return Err(invalid());
    }
    Ok((key, evidence))
}

fn json_objects_from_lines(text: &str) -> Vec<Vec<(String, expression::json::Json)>> {
    let mut objects = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(expression::json::Json::Obj(fields)) = expression::json::parse(line) {
            objects.push(fields);
        }
    }
    objects
}

fn json_objects_from_array(text: &str) -> Vec<Vec<(String, expression::json::Json)>> {
    let mut objects = Vec::new();
    if let Some(expression::json::Json::Arr(items)) = expression::json::parse(text.trim()) {
        for item in items {
            if let expression::json::Json::Obj(fields) = item {
                objects.push(fields);
            }
        }
    }
    objects
}

impl Engine {
    pub(super) async fn recover_import_staging(
        &self,
        checkpoint: u64,
        stamps: &BlockStamps,
    ) -> Result<()> {
        let evidence_path = self.txn.wal_path().with_file_name("copy-recovery");
        let previous = CopyEvidence::read(&evidence_path).await?;
        let mut pending = HashMap::new();
        let root = self.dir.join("import");
        let staging = numbered_directories(&root, "import").await;
        if let Err(err) = &staging {
            common::log_warn!("COPY staging scan failed: {err}");
        }
        if staging.as_ref().is_ok_and(Vec::is_empty) && previous.is_empty() {
            return Ok(());
        }
        let mut deferred: HashMap<(u64, u64), Vec<u32>> = HashMap::new();
        for meta in self.storage.catalog.list_tables()? {
            let db = self.database_id_of(&meta.name);
            let table = format!("db_{db}/tbl_{}", meta.id);
            let (candidates, incomplete) = self
                .import_segment_candidates(&table, db, meta.id, &staging, &previous)
                .await?;
            for (id, dirs) in candidates {
                let key = (db, meta.id, id);
                let evidence = previous.get(&key).copied().unwrap_or(CopyEvidence {
                    checkpoint,
                    creation: stamps.creations.get(&key).copied(),
                });
                let version = self
                    .blocks_root()
                    .join(storage::format::block_dir(db, meta.id, id, 0))
                    .join(storage::format::VERSION_FILE);
                if let Err(err) = self
                    .recover_import_segment(&meta.name, id, &dirs, &version, evidence, incomplete)
                    .await
                {
                    common::log_warn!("deferring COPY recovery for {table}/seg_{id}: {err}");
                    deferred.entry((db, meta.id)).or_default().push(id);
                    pending.insert(key, evidence);
                }
            }
        }
        if !pending.is_empty() {
            if let Some(&last) = staging.iter().flatten().max() {
                self.txn.observe_staging_txn(last)?;
            }
        }
        if pending != previous {
            CopyEvidence::save(evidence_path, pending).await?;
        }
        self.deferred_imports
            .set(deferred)
            .expect("one staging scan per open");
        Ok(())
    }

    pub(crate) fn deferred_import_segments(&self, db: u64, table: u64) -> &[u32] {
        self.deferred_imports
            .get()
            .and_then(|map| map.get(&(db, table)))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    async fn recover_import_segment(
        &self,
        table: &str,
        id: u32,
        dirs: &[PathBuf],
        version: &Path,
        evidence: CopyEvidence,
        incomplete: bool,
    ) -> Result<()> {
        let scheduler = crate::scheduler::scheduler();
        let rollback = self
            .import_segment_rollback(dirs, version, evidence, incomplete)
            .await?;
        if rollback {
            let dir = dirs
                .first()
                .ok_or_else(|| Error::Storage("missing COPY staging association".into()))?;
            let marker = dir.join("rollback");
            let intent = marker.clone();
            scheduler
                .spawn_blocking(move || storage::format::write_synced_direct(&intent, b"rollback"))
                .await
                .map_err(|e| Error::io(&marker, e))?;
            self.remove_import_segments(table, &[id], None).await?;
            self.invalidate_block_mirror(table);
        }
        // Retire the association before the allocator can reuse the ID. A
        // stale staging directory must never act on a successor's block zero.
        for dir in dirs {
            tokio::fs::remove_dir_all(dir)
                .await
                .map_err(|e| Error::io(dir, e))?;
            let removed = dir.clone();
            scheduler
                .spawn_blocking(move || storage::format::sync_parent(&removed))
                .await
                .map_err(|e| Error::io(dir, e))?;
        }
        Ok(())
    }

    async fn import_segment_candidates(
        &self,
        table: &str,
        db: u64,
        table_id: u64,
        staging: &Result<Vec<u64>>,
        previous: &HashMap<SegmentKey, CopyEvidence>,
    ) -> Result<(HashMap<u32, Vec<PathBuf>>, bool)> {
        let mut candidates: HashMap<u32, Vec<PathBuf>> = HashMap::new();
        let mut incomplete = staging.is_err();
        for &txn_id in staging.iter().flatten() {
            let dir = self.import_staging_root(txn_id).join(table);
            match numbered_directories(&dir, "seg_").await {
                Ok(ids) => {
                    for id in ids.into_iter().filter_map(|id| u32::try_from(id).ok()) {
                        candidates
                            .entry(id)
                            .or_default()
                            .push(dir.join(format!("seg_{id}")));
                    }
                }
                Err(err) => {
                    common::log_warn!("COPY staging scan failed for {table}: {err}");
                    incomplete = true;
                }
            }
        }
        // An incomplete list cannot prove a block belongs to a COPY. Keep
        // every verifiable segment available and defer the ambiguous ones.
        if incomplete {
            for segment in numbered_directories(&self.blocks_root().join(table), "seg_").await? {
                if let Ok(id) = u32::try_from(segment) {
                    candidates.entry(id).or_default();
                }
            }
        }
        for &(database, owner, id) in previous.keys() {
            if (database, owner) == (db, table_id) {
                candidates.entry(id).or_default();
            }
        }
        Ok((candidates, incomplete))
    }

    async fn import_segment_rollback(
        &self,
        dirs: &[PathBuf],
        version: &Path,
        evidence: CopyEvidence,
        incomplete: bool,
    ) -> Result<bool> {
        let mut rollback = false;
        for dir in dirs {
            let marker = dir.join("rollback");
            rollback |= tokio::fs::try_exists(&marker)
                .await
                .map_err(|e| Error::io(&marker, e))?;
        }
        if !rollback {
            match tokio::fs::read(version).await {
                Ok(bytes) => {
                    let block = storage::format::BlockVersionFile::decode(&bytes)
                        .map_err(|err| Error::Storage(format!("{}: {err}", version.display())))?;
                    if let Some(first) = block.created.get(0) {
                        self.txn.observe_recovered_ts(first.create_ts);
                        rollback = !evidence.covers(first.create_ts);
                    }
                }
                Err(err) if !incomplete && err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(Error::io(version, err)),
            }
        }
        if incomplete && rollback {
            return Err(Error::Storage("incomplete COPY staging scan".into()));
        }
        Ok(rollback)
    }

    table_gate_accessor!(import_gate, import_gates, tokio::sync::RwLock<()>);

    /// Marks `table` as having an `IMPORT` in flight until the guard drops.
    ///
    /// The reference's `NewTxn::Import` builds every index's chunk **once**, at
    /// the end of the transaction (`PopulateIndex`), so nothing in the staging
    /// loop may dump. The port feeds the same per-batch index hooks an `INSERT`
    /// does, and those hooks carry the append path's triggers (the row capacity
    /// and the memory quota's waterlines); this flag turns them off for the
    /// table being imported into.
    /// Marks `table` as having a write in flight, until the guard drops.
    ///
    /// **The marker and an index seal share one exclusion.** The dump takes
    /// `flush_lock` *after* it has checked `has_staging_import`
    /// (`index_build.rs::dump_index_transaction`), so a marker set without that
    /// lock can land between the check and the seal: the dump then publishes a
    /// chunk over a slice of the import's rows, which is exactly the split
    /// `index_build.rs` says an import must avoid. Taking the lock here orders
    /// the two - a dump either sees the marker or has already finished - and
    /// the guard holds no guard across its life, only the marker.
    ///
    /// The marker means "these rows are not settled yet", not "uncommitted":
    /// the import commits before it inserts into the tails (`import_literal_rows`
    /// commits, then stages). What it protects is the segment's shape, so a
    /// partial chunk cannot be published under it.
    async fn stage_import(&self, table: &str, txn_id: u64) -> Result<ImportStaging<'_>> {
        // An interrupted COPY can leave partial blocks before its transaction
        // ID reaches the WAL. Never adopt them when a new process reuses the ID.
        let root = self.import_staging_root(txn_id);
        if let Err(err) = tokio::fs::remove_dir_all(&root).await {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(Error::io(&root, err));
            }
        }
        let key = self.table_key(table);
        let row_counter = {
            // Exclusive: a dump holds the read side of `flush_lock` across its
            // decisive marker check, seal and publish, so only a writer-side
            // acquisition excludes it. A shared read here let the marker be
            // raised after the dump's check while its read guard was held.
            let _serial = self.storage.flush_lock.write().await;
            let mut tables = self.tables.lock().unwrap();
            let entry = tables.entry(key.clone()).or_default();
            entry.staging_imports += 1;
            entry.row_counter
        };
        Ok(ImportStaging {
            engine: self,
            key,
            table: self.qualified_table(table),
            root,
            cursor: None,
            row_counter,
            segments: Vec::new(),
            batches: Vec::new(),
            staged: Vec::new(),
            committed: false,
        })
    }

    async fn finish_copy_staging(
        &self,
        txn: Txn,
        staged: Result<()>,
        mut staging: ImportStaging<'_>,
    ) -> Result<QueryResult> {
        let count = staging.batches.iter().sum::<usize>();
        let committed = match staged {
            Ok(()) if count != 0 => self
                .commit_import_chunk(&staging.table, txn, &staging.segments, &staging.batches)
                .await
                .map(Some),
            Ok(()) => Ok(None),
            Err(error) => Err(error),
        };
        match committed {
            Err(error) => {
                self.rollback_index_rows(&staging.table, &staging.staged);
                staging.staged.clear();
                self.rollback_staged_import(&staging.table, &staging.segments, &staging.root)
                    .await?;
                return Err(error);
            }
            Ok(Some((_ts, durability))) => {
                // A failed sync after append is an uncertain durability result.
                // Keep both the blocks and the index entries for that frame.
                staging.committed();
                let root = staging.root.clone();
                self.flush_leaf(move |_| {
                    storage::chunk_store::chunk_store()
                        .remove_tree(&root)
                        .map_err(|error| Error::io(&root, error))
                })
                .await?;
                durability?;
                self.dump_spann_over_capacity(&staging.table).await;
                self.seal_pending_over_budget(&staging.table).await;
            }
            Ok(None) => {}
        }
        Ok(QueryResult::Inserted { count })
    }

    /// Loads a CSV file into `table` (`COPY t FROM …`). The path may be absolute
    /// or the Infinity fixture path `/var/infinity/test_data/…`, which is mapped
    /// onto `INFINITY_DATA_DIR` (default `test/data`) if present.
    pub(crate) async fn copy_from(
        &self,
        table: &str,
        path: &str,
        opts: &[(String, String)],
    ) -> Result<QueryResult> {
        let table = self.qualified_table(table);
        let path = path.to_owned();
        let opts = opts.to_vec();
        // The whole COPY (staging, commit, index population and rollback on
        // error) is one owned task: dropping the request must not drop
        // `ImportStaging` and undo its postings/row counter while the commit
        // it started is still running.
        self.run_admitted(move |engine| {
            Box::pin(async move { engine.run_copy_from(&table, &path, &opts).await })
        })
        .await
    }

    async fn run_copy_from(
        &self,
        table: &str,
        path: &str,
        opts: &[(String, String)],
    ) -> Result<QueryResult> {
        let admission = self.import_gate(table);
        let _import = admission.write().await;
        // `NewTxn::Import` is **one** transaction: it writes every block and
        // commits once. The extent each segment ends up with is what decides
        // how many index chunks the mirror publishes for it.
        let before = self.segment_row_counts(table);
        let result = self.copy_from_inner(table, path, opts).await;
        if result.is_ok() {
            self.settle_import_extent(table, &before);
            self.bump_writes(table);
            self.note_table_access(table);
        }
        result
    }

    // Only race source reads with shutdown. Once staging starts, a cancelled
    // read returns through finish_copy_staging so the normal rollback runs.
    async fn read_import_source<T>(
        &self,
        read: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut shutdown = self.shutdown_requested.subscribe();
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => Err(Error::Cancelled),
            result = read => result,
        }
    }

    async fn copy_from_inner(
        &self,
        table: &str,
        path: &str,
        opts: &[(String, String)],
    ) -> Result<QueryResult> {
        // The import writes its blocks inside its own commit, so a background
        // compaction must not run between the commit and the write.
        let gate = self.batch_gate(table);
        let _batch = gate.lock().await;
        if self.table_meta_lookup(table)?.is_none() {
            return Err(Error::NotFound(format!("table '{table}'")));
        }
        let resolved = resolve_data_path(path);
        let format = opts
            .iter()
            .find(|(k, _)| k == "FORMAT")
            .map(|(_, v)| v.to_ascii_uppercase());
        // The binary formats parse into the same literal rows the CSV path
        // builds, then commit them the same way. A file that cannot be opened
        // is an error here just as it is on the CSV path - an empty import
        // would make a missing fixture look like an empty file.
        if let Some(result) = self
            .try_copy_special_format(table, &resolved, format.as_deref())
            .await?
        {
            return Ok(result);
        }
        let delim = opts
            .iter()
            .find(|(k, _)| k == "DELIMITER")
            .map(|(_, v)| decode_delimiter(v))
            .unwrap_or(',');
        let types_for_scan = self.column_types(table)?;
        let defaults = self.table_defaults(table)?;
        // `FORMAT JSONL` (one object per line) and `FORMAT JSON` (one array)
        // are small in practice; the CSV path streams.
        if let Some(result) = self
            .copy_from_json_format(table, &resolved, opts, &types_for_scan, &defaults)
            .await?
        {
            return Ok(result);
        }
        // CSV: read line by line and commit in blocks, so an 8-million-row
        // import does not hold the file and its parsed rows in memory.
        //
        // The read is **async**: an 8M-row file read line by line on a worker
        // would hold that worker for the whole statement (`AGENTS.md` §7.2),
        // and the statement's own commit work needs the same runtime. The
        // buffer is `tokio::io::BufReader`, so a slow disk yields the worker
        // between batches instead of parking it.
        // The reference fails the statement when it cannot open the file
        // (`PhysicalImport::NewImportCSV`: `fopen` NULL -> `UnrecoverableError`).
        // Reporting an empty import instead hid a missing fixture behind an
        // empty table, which is indistinguishable from "the file had no rows":
        // three `.slt` files reported a *query mismatch* when the only problem
        // was that their 20k-row CSV had not been generated.
        let pending_header = opts
            .iter()
            .any(|(k, v)| k == "HEADER" && v.eq_ignore_ascii_case("true"));
        self.copy_csv_stream(
            table,
            &resolved,
            delim,
            &types_for_scan,
            &defaults,
            pending_header,
        )
        .await
    }

    async fn read_whole_import_source(&self, resolved: &std::path::Path) -> Result<Vec<u8>> {
        // The whole file is only read for the formats that need it in one
        // piece (the JSON forms). CSV streams, and so does every binary vector
        // format: a 3.8 GB fvecs read with `std::fs::read` held the bytes, the
        // text rows, the published values and the append buffer at once.
        self.read_import_source(async {
            tokio::fs::read(resolved)
                .await
                .map_err(|e| Error::io(resolved, e))
        })
        .await
    }

    async fn try_copy_special_format(
        &self,
        table: &str,
        resolved: &std::path::Path,
        format: Option<&str>,
    ) -> Result<Option<QueryResult>> {
        let elem_width = match format {
            Some("FVECS") => Some(4usize),
            Some("BVECS") => Some(1usize),
            _ => None,
        };
        if let Some(elem_width) = elem_width {
            return Ok(Some(
                self.copy_from_binary_vectors(table, resolved, elem_width)
                    .await?,
            ));
        }
        match format {
            Some("CSR") => {
                let bytes = self.read_whole_import_source(resolved).await?;
                let rows = self.csr_sparse_rows(table, &bytes)?;
                Ok(Some(self.import_literal_rows(table, rows).await?))
            }
            Some("PARQUET") => Ok(Some(self.copy_from_parquet(table, resolved).await?)),
            _ => Ok(None),
        }
    }

    async fn copy_from_json_format(
        &self,
        table: &str,
        resolved: &std::path::Path,
        opts: &[(String, String)],
        types_for_scan: &[String],
        defaults: &[Option<String>],
    ) -> Result<Option<QueryResult>> {
        let format_of = |name: &str| {
            opts.iter()
                .any(|(k, v)| k == "FORMAT" && v.eq_ignore_ascii_case(name))
        };
        if !(format_of("JSONL") || format_of("JSON")) {
            return Ok(None);
        }
        // Same rule as CSV: an unreadable file is an error, not an empty
        // import (the reference fails the statement). The `Error::io` keeps
        // the original cause - a permission error is not a missing file.
        let bytes_in = self.read_whole_import_source(resolved).await?;
        let text = String::from_utf8_lossy(&bytes_in).into_owned();
        let result = if format_of("JSONL") {
            self.copy_from_jsonl(table, &text, types_for_scan, defaults)
                .await?
        } else {
            self.copy_from_json(table, &text, types_for_scan, defaults)
                .await?
        };
        Ok(Some(result))
    }

    async fn copy_csv_stream(
        &self,
        table: &str,
        resolved: &std::path::Path,
        delim: char,
        types_for_scan: &[String],
        defaults: &[Option<String>],
        mut pending_header: bool,
    ) -> Result<QueryResult> {
        let file = self
            .read_import_source(async {
                tokio::fs::File::open(resolved)
                    .await
                    .map_err(|e| Error::io(resolved, e))
            })
            .await?;
        let mut shutdown = self.shutdown_requested.subscribe();
        let stopping = shutdown.wait_for(|stop| *stop);
        tokio::pin!(stopping);
        let mut reader = tokio::io::BufReader::new(file);
        let not_nulls = self.table_meta(table)?.not_nulls;
        let txn = self.txn.begin();
        // `NewTxn::Import`: the reference stages the whole statement into one
        // transaction and only populates the indexes at its end, so nothing
        // dumps from the staging loop. Marking the table for the duration keeps
        // the append path's capacity/quota triggers off - see
        // `TableEntry::staging_imports`.
        let mut staging = self.stage_import(table, txn.id).await?;
        let staged = async {
            loop {
                let mut batch: Vec<Vec<Literal>> = Vec::with_capacity(Self::COPY_BATCH_ROWS);
                let mut eof = false;
                while batch.len() < Self::COPY_BATCH_ROWS {
                    let mut line = String::new();
                    use tokio::io::AsyncBufReadExt;
                    let read = tokio::select! {
                        biased;
                        _ = &mut stopping => return Err(Error::Cancelled),
                        read = reader.read_line(&mut line) => read,
                    };
                    match read {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(e) => return Err(Error::io(resolved, e)),
                    }
                    let line = line.trim_end_matches(['\n', '\r']);
                    if line.is_empty() {
                        continue;
                    }
                    let fields: Vec<String> = csv_fields(line, delim);
                    if pending_header {
                        pending_header = false;
                        check_csv_header(&fields, types_for_scan)?;
                        continue;
                    }
                    batch.push(prepare_csv_cells(
                        fields,
                        types_for_scan,
                        defaults,
                        &not_nulls,
                    )?);
                }
                if !batch.is_empty() {
                    self.stage_import_batch(table, &batch, &[], types_for_scan, &mut staging)
                        .await?;
                    self.seal_text_over_capacity(table).await;
                }
                if eof {
                    break;
                }
            }
            Ok(())
        }
        .await;
        self.finish_copy_staging(txn, staged, staging).await
    }

    /// Loads a `FORMAT JSONL` copy: one JSON object per line, keyed by column
    /// name. Sparse columns come as `{index: value}` objects (float) or index
    /// arrays (bit); everything else is a scalar.
    pub(crate) async fn copy_from_jsonl(
        &self,
        table: &str,
        text: &str,
        types: &[String],
        defaults: &[Option<String>],
    ) -> Result<QueryResult> {
        let objects = json_objects_from_lines(text);
        self.insert_json_objects(table, &objects, types, defaults)
            .await
    }

    /// Loads a `FORMAT JSON` copy: the whole file is one JSON array whose
    /// elements are objects keyed by column name.
    pub(crate) async fn copy_from_json(
        &self,
        table: &str,
        text: &str,
        types: &[String],
        defaults: &[Option<String>],
    ) -> Result<QueryResult> {
        let objects = json_objects_from_array(text);
        self.insert_json_objects(table, &objects, types, defaults)
            .await
    }

    /// Inserts one row per JSON object (keyed by column name). Sparse columns
    /// come as `{index: value}` objects (float) or index arrays (bit);
    /// everything else is a scalar.
    ///
    /// The rows then take [`Self::import_literal_rows`], the same commit every
    /// other `COPY` format uses. This used to commit them here instead, with a
    /// hand-written transaction that published the rows but never wrote their
    /// block: `COPY … FORMAT JSONL` left chunks on disk and no `seg_0`, so the
    /// rows read back fine until the process restarted and then `count(*)` was
    /// 0 while `CSV` was unaffected (a silent loss of the whole file).
    pub(crate) async fn insert_json_objects(
        &self,
        table: &str,
        objects: &[Vec<(String, expression::json::Json)>],
        types: &[String],
        defaults: &[Option<String>],
    ) -> Result<QueryResult> {
        let schema = self.table_schema(table)?;
        let mut rows: Vec<Vec<Literal>> = Vec::new();
        for fields in objects {
            let cells = json_row_cells(&schema, types, defaults, fields);
            validate_json_row_cells(&cells, types)?;
            rows.push(cells);
        }
        if rows.is_empty() {
            return Ok(QueryResult::Inserted { count: 0 });
        }
        self.import_literal_rows(table, rows).await
    }

    /// Writes `table` to a file (`COPY t TO …`): CSV, JSONL, or the binary
    /// `fvecs` (per row: `i32 dim` followed by `dim` little-endian `f32`).
    /// Commits `rows` (one `Vec<Literal>` per row) as one import transaction:
    /// `ApplySegmentIDs`, the `ImportV2` frame, the block write and the
    /// published rows. Every import format parses into the same literals and
    /// lands here.
    async fn import_literal_rows(
        &self,
        table: &str,
        rows: Vec<Vec<Literal>>,
    ) -> Result<QueryResult> {
        let txn = self.txn.begin();
        let types = self.column_types(table)?;
        let mut staging = self.stage_import(table, txn.id).await?;
        let staged = async {
            for batch in rows.chunks(Self::COPY_BATCH_ROWS) {
                self.stage_import_batch(table, batch, &[], &types, &mut staging)
                    .await?;
            }
            Ok(())
        }
        .await;
        self.finish_copy_staging(txn, staged, staging).await
    }

    async fn stage_import_batch(
        &self,
        table: &str,
        batch: &[Vec<Literal>],
        slots: &[Option<Vec<Option<Vec<u8>>>>],
        types_for_scan: &[String],
        staging: &mut ImportStaging<'_>,
    ) -> Result<()> {
        let schema = self.table_schema(table).unwrap_or_default();
        // Resolved once per batch, not per cell: both take the catalog lock.
        let defaults = self.table_defaults(table).unwrap_or_default();
        let mut done = 0usize;
        while done < batch.len() {
            let mut current = staging.cursor.take();
            if current
                .as_ref()
                .is_some_and(|c| c.offset as usize >= Self::SEGMENT_CAPACITY)
            {
                current = None;
            }
            let room = current.as_ref().map_or(Self::SEGMENT_CAPACITY, |c| {
                Self::SEGMENT_CAPACITY - c.offset as usize
            });
            let take = (batch.len() - done).min(room);
            let (range, next_cursor) = match current {
                Some(cursor) => self.reserve_import_rows(table, take, cursor).await?,
                None => {
                    let opened = self.begin_import(table).await?;
                    staging.segments.push(opened.segment);
                    self.reserve_import_rows(table, take, opened).await?
                }
            };
            let base = range.base;
            staging.cursor = Some(next_cursor);
            staging.batches.push(take);
            self.note_index_insert(table, take);
            // The batch's values go into the append buffer **now**, not at the
            // commit: keeping the stored text until then meant holding every
            // row twice (its text and, after the commit, its values). On GIST
            // 1M that text is 6.6 KB per row - 6.6 GB - and the peak was
            // 13.5 GiB. The rows are stamped only when the commit succeeds
            // (`note_append` with `ts: None` here, `settle_append_at` there), so
            // a reader sees none of them until then, exactly like the
            // reference's `AppendInBlock` before `CommitBottomAppend`.
            // Row by row, straight into the buffer: a whole batch of parsed
            // values held first and copied in afterwards doubles the working
            // set of an import that is already carrying its text.
            // The blocks this run fills completely are written from their
            // slots first: no text, no `Value`, and their rows never enter the
            // append buffer. Only what is left (a block still filling, the
            // statement's tail) is published as values.
            let slot_staged = self
                .stage_complete_slot_blocks(table, done, take, base, slots, &staging.root)
                .await?;
            let slot_staged: std::collections::HashSet<usize> = slot_staged.into_iter().collect();
            // A record that arrived as bytes (`fvecs`) has no literal row;
            // its cell text comes from the slot, which is the same text the
            // block writer stores. Everything else (CSV) already has one.
            let published = self.build_published_rows(
                table,
                &defaults,
                types_for_scan,
                &batch[done..done + take],
                slots,
                done,
                base,
                &slot_staged,
            )?;
            // One buffer call for the batch: the hook resolves the schema,
            // the coercions and the append log once per call, and paying that
            // per row made the staging loop's own bookkeeping quadratic.
            if !published.is_empty() {
                self.refresh_block_mirror_extra(table, &published)?;
            }
            // Every block this batch completed goes to the staging directory
            // now, and its rows leave the append buffer: that is what bounds an
            // import's memory. The reference does the same - one `DataBlock` per
            // `DEFAULT_BLOCK_CAPACITY` rows, written to
            // `<temp>/import<txn>/db_/tbl_/seg_/blk_/` and moved into the data
            // directory by the commit (`NewTxn::Import`).
            //
            // Without it the whole file stays resident as parsed values: GIST
            // 1M is 960 dimensions per row, so that is ~6.6 GB of text and the
            // values built from it, and the import peaked at 14.5 GiB.
            // A row the reader already has as block-file bytes (`fvecs`,
            // `bvecs`) is written from those rather than from its text: the
            // bytes are the same, and the `encode_value_with_shape` parse it
            // would have taken is skipped. `slots` is indexed by batch position
            // while `published` is keyed by row id, and a run can span a segment
            // boundary, hence the `seq - base` hop.
            self.stage_import_blocks(table, published, &staging.root)
                .await?;
            // Both hooks take a lock and allocate per row; on a table with no
            // secondary index or no text/vector index they find nothing eight
            // million times over.
            self.apply_import_batch_indexes(
                table,
                &schema,
                &batch[done..done + take],
                slots,
                types_for_scan,
                done,
                base,
                staging,
            )
            .await?;
            done += take;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_published_rows(
        &self,
        table: &str,
        defaults: &[Option<String>],
        types_for_scan: &[String],
        batch: &[Vec<Literal>],
        slots: &[Option<Vec<Option<Vec<u8>>>>],
        done: usize,
        base: usize,
        slot_staged: &std::collections::HashSet<usize>,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        let mut published: Vec<(usize, Vec<Value>)> = Vec::with_capacity(batch.len());
        for (k, row) in batch.iter().enumerate() {
            if slot_staged.contains(&(base + k)) {
                continue;
            }
            if !row.is_empty() {
                // Straight to values, as `INSERT` does: the stored text form
                // spells SQL NULL and the string `null` alike.
                let rendered: Vec<String> = row.iter().map(Literal::to_slt_string).collect();
                let values =
                    super::state::literal_row_values(row, &rendered, types_for_scan, defaults)?;
                published.push((base + k, values));
                continue;
            }
            let encoded = match slots.get(done + k).and_then(|s| s.as_ref()) {
                Some(slot_bytes) => slot_to_cell_text(types_for_scan, slot_bytes),
                None => String::new(),
            };
            let values =
                match self.parse_stored_row(table, defaults, types_for_scan, encoded.as_bytes()) {
                    Ok(values) => values,
                    // Never drop a row because its text form would not parse:
                    // the cells are that text, which is what the writer stores.
                    Err(_) => common::row_text::split(&encoded)
                        .into_iter()
                        .map(|c| Value::Str(c.into_owned()))
                        .collect(),
                };
            published.push((base + k, values));
        }
        Ok(published)
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_import_batch_indexes(
        &self,
        table: &str,
        schema: &[String],
        batch: &[Vec<Literal>],
        slots: &[Option<Vec<Option<Vec<u8>>>>],
        types_for_scan: &[String],
        done: usize,
        base: usize,
        staging: &mut ImportStaging<'_>,
    ) -> Result<()> {
        let take = batch.len();
        let secondary_targets = if self.has_secondary_indexes(table) {
            self.secondary_targets(table, schema)
        } else {
            Vec::new()
        };
        let needs_texts = self.has_text_or_vector_indexes(table);
        let mut texts_by_row: Vec<(usize, Vec<String>)> = Vec::with_capacity(take);
        staging.note((0..take).map(|k| base + k));
        for (k, row) in batch.iter().enumerate() {
            self.insert_secondary_keys(&secondary_targets, base + k, row)?;
            if needs_texts {
                let cells = if row.is_empty() {
                    slots
                        .get(done + k)
                        .and_then(Option::as_ref)
                        .map(|values| {
                            common::row_text::split(&slot_to_cell_text(types_for_scan, values))
                                .into_iter()
                                .map(|cell| cell.into_owned())
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    row.iter().map(|v| v.to_slt_string()).collect()
                };
                texts_by_row.push((base + k, cells));
            }
        }
        if needs_texts {
            // One batch for the full-text columns: tokenise without the
            // column lock, insert under it once.
            let text_batch: Vec<(usize, &[String])> = texts_by_row
                .iter()
                .map(|(seq, cells)| (*seq, cells.as_slice()))
                .collect();
            self.update_text_indexes_batch_async(table, &text_batch, schema, None)
                .await;
            // The HNSW graphs take the whole run at once: `insert_batch`
            // is what carries the bucket fan-out (`InsertVecs` in the
            // reference), and feeding it row by row made a 1M-row import a
            // single-core graph build.
            let vector_batch: Vec<(usize, &[String])> = texts_by_row
                .iter()
                .map(|(seq, cells)| (*seq, cells.as_slice()))
                .collect();
            self.note_hnsw_insert_batch(table, &vector_batch, None)
                .await;
            for (seq, texts) in &texts_by_row {
                self.note_ivf_insert(table, *seq as u64, texts);
            }
        }
        Ok(())
    }

    /// `COPY … FROM … WITH (FORMAT fvecs|bvecs)`: records are streamed and
    /// staged in `COPY_BATCH_ROWS` batches inside **one** transaction.
    ///
    /// `NewTxn::Import` is one transaction for the whole statement, so every
    /// batch stages into a single `Txn` exactly like the CSV path. What changes
    /// is residency: neither the file's bytes nor its formatted text are ever
    /// all held. A 3.8 GB GIST import used to keep the file, the text rows, the
    /// published values and the append buffer at the same time.
    async fn copy_from_binary_vectors(
        &self,
        table: &str,
        path: &std::path::Path,
        elem_width: usize,
    ) -> Result<QueryResult> {
        let types_for_scan = self.column_types(table)?;
        let mut reader = self
            .read_import_source(self.open_binary_vector_reader(table, path, elem_width))
            .await?;
        let txn = self.txn.begin();
        let mut staging = self.stage_import(table, txn.id).await?;
        let staged = async {
            loop {
                // The records as their block-file bytes. A complete block is
                // written from these and never becomes text at all.
                let slots = self
                    .read_import_source(async {
                        let mut slots = Vec::with_capacity(Self::COPY_BATCH_ROWS);
                        while slots.len() < Self::COPY_BATCH_ROWS {
                            match reader.next_slot().await? {
                                Some(slot) => slots.push(Some(slot)),
                                None => break,
                            }
                        }
                        Ok(slots)
                    })
                    .await?;
                if slots.is_empty() {
                    break;
                }
                let n = slots.len();
                // The reader gives slots; a row only needs its text when it lands
                // in the append buffer, which `stage_import_batch` decides per
                // block. `batch` therefore carries one placeholder per record.
                let batch: Vec<Vec<Literal>> = vec![Vec::new(); n];
                self.stage_import_batch(table, &batch, &slots, &types_for_scan, &mut staging)
                    .await?;
                if n < Self::COPY_BATCH_ROWS {
                    break;
                }
            }
            Ok(())
        }
        .await;
        self.finish_copy_staging(txn, staged, staging).await
    }

    /// Opens a binary vector file for record-by-record reading (`FORMAT
    /// FVECS`, `FORMAT BVECS`): each record is an `i32 dim` followed by `dim`
    /// elements, `elem_width` bytes each.
    ///
    /// The reader is pull-based rather than callback-based so the caller can
    /// `.await` between batches: a 3.8 GB GIST import must stage 8192 rows,
    /// commit their block and drop them, not hold the file's text.
    async fn open_binary_vector_reader(
        &self,
        table: &str,
        path: &std::path::Path,
        elem_width: usize,
    ) -> Result<BinaryVectorReader> {
        let types = self.column_types(table)?;
        if types.len() != 1 {
            return Err(Error::Invalid(format!(
                "import: the format needs a table with exactly one vector column, got {}",
                types.len()
            )));
        }
        let declared = type_dim(&types[0]).unwrap_or(0);
        // The reference fails the statement when the file cannot be opened
        // (`PhysicalImport::NewImportFVECS`: `fopen` NULL -> error). An empty
        // import here made a missing fixture look like an empty file.
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| Error::io(path, e))?;
        Ok(BinaryVectorReader {
            inner: tokio::io::BufReader::with_capacity(1 << 20, file),
            declared,
            elem_width,
            path: path.to_path_buf(),
        })
    }

    /// One literal row per row of a CSR sparse matrix (`FORMAT CSR`):
    /// `i64 nrow`, `i64 ncol`, `i64 nnz`, `(nrow + 1)` row offsets, `nnz` `i32`
    /// column indices and `nnz` `f32` values.
    fn csr_sparse_rows(&self, table: &str, bytes: &[u8]) -> Result<Vec<Vec<Literal>>> {
        let types = self.column_types(table)?;
        if types.len() != 1 || !is_sparse_type(&types[0]) {
            return Err(Error::Invalid(
                "import: csr needs a table with exactly one sparse column".into(),
            ));
        }
        if bytes.len() < 24 {
            return Err(Error::Invalid("import: the csr file is truncated".into()));
        }
        let i64_at = |at: usize| -> i64 {
            i64::from_le_bytes(bytes[at..at + 8].try_into().expect("header is checked"))
        };
        let nrow = i64_at(0);
        let ncol = i64_at(8);
        let nnz = i64_at(16);
        if nrow < 0 || ncol < 0 || nnz < 0 {
            return Err(Error::Invalid("import: the csr header is invalid".into()));
        }
        let (nrow, nnz) = (nrow as usize, nnz as usize);
        let offsets_at = 24;
        let indices_at = offsets_at + (nrow + 1) * 8;
        let values_at = indices_at + nnz * 4;
        if bytes.len() != values_at + nnz * 4 {
            return Err(Error::Invalid(
                "import: the csr file's size does not match its header".into(),
            ));
        }
        let declared = type_dim(&types[0]).unwrap_or(0);
        if declared != 0 && declared != ncol as usize {
            return Err(Error::Invalid(format!(
                "import: the file's dimension ({ncol}) does not match the column's ({declared})"
            )));
        }
        let mut rows = Vec::with_capacity(nrow);
        for row in 0..nrow {
            rows.push(vec![csr_row_literal(
                bytes, row, offsets_at, indices_at, values_at, nnz,
            )?]);
        }
        Ok(rows)
    }

    /// Fetch one row group asynchronously, then decode one Arrow batch per
    /// blocking job. All groups share one staging guard and one WAL commit.
    async fn copy_from_parquet(&self, table: &str, path: &std::path::Path) -> Result<QueryResult> {
        use parquet::arrow::async_reader::ParquetRecordBatchStreamBuilder;
        let types = Arc::new(self.column_types(table)?);
        let builder = self
            .read_import_source(async {
                let file = tokio::fs::File::open(path)
                    .await
                    .map_err(|e| Error::io(path, e))?;
                ParquetRecordBatchStreamBuilder::new(file)
                    .await
                    .map_err(|e| Error::Invalid(format!("import: {e}")))
            })
            .await?;
        // `CheckParquetColumns`: the file has one column per table column and
        // each one has the Arrow type the column declares.
        let file_schema = builder.schema().clone();
        validate_parquet_schema(&file_schema, &types)?;
        let mut stream = builder
            .with_batch_size(Self::COPY_BATCH_ROWS)
            .build()
            .map_err(|e| Error::Invalid(format!("import: {e}")))?;
        let txn = self.txn.begin();
        let mut staging = self.stage_import(table, txn.id).await?;
        let staged = async {
            // Row groups can end in the middle of a storage block. Carry
            // that suffix into the next group and stage only one final tail.
            let mut pending = Vec::with_capacity(Self::COPY_BATCH_ROWS);
            while let Some(mut group) = self
                .read_import_source(async {
                    stream
                        .next_row_group()
                        .await
                        .map_err(|e| Error::Invalid(format!("import: {e}")))
                })
                .await?
            {
                loop {
                    let schema = Arc::clone(&types);
                    let (reader, decoded) = crate::scheduler::scheduler()
                        .spawn_blocking(move || {
                            let batch = group
                                .next()
                                .map(|batch| {
                                    let batch = batch
                                        .map_err(|e| Error::Invalid(format!("import: {e}")))?;
                                    Self::decode_parquet_batch(&schema, &batch)
                                })
                                .transpose();
                            (group, batch)
                        })
                        .await;
                    group = reader;
                    let Some(rows) = decoded? else { break };
                    self.stage_parquet_rows(table, &types, &mut staging, &mut pending, rows)
                        .await?;
                }
            }
            self.flush_parquet_pending(table, &types, &mut staging, &pending)
                .await
        }
        .await;
        self.finish_copy_staging(txn, staged, staging).await
    }

    async fn stage_parquet_rows(
        &self,
        table: &str,
        types: &[String],
        staging: &mut ImportStaging<'_>,
        pending: &mut Vec<Vec<Literal>>,
        mut rows: Vec<Vec<Literal>>,
    ) -> Result<()> {
        let room = Self::COPY_BATCH_ROWS - pending.len();
        if rows.len() < room {
            pending.append(&mut rows);
            return Ok(());
        }
        pending.extend(rows.drain(..room));
        self.stage_import_batch(table, pending, &[], types, staging)
            .await?;
        *pending = rows;
        Ok(())
    }

    async fn flush_parquet_pending(
        &self,
        table: &str,
        types: &[String],
        staging: &mut ImportStaging<'_>,
        pending: &[Vec<Literal>],
    ) -> Result<()> {
        if !pending.is_empty() {
            self.stage_import_batch(table, pending, &[], types, staging)
                .await?;
        }
        Ok(())
    }

    fn decode_parquet_batch(
        types: &[String],
        batch: &arrow_array::RecordBatch,
    ) -> Result<Vec<Vec<Literal>>> {
        let mut rows = Vec::with_capacity(batch.num_rows());
        if batch.num_columns() != types.len() {
            return Err(Error::Invalid(format!(
                "import: the file has {} columns but the table has {}",
                batch.num_columns(),
                types.len()
            )));
        }
        for row in 0..batch.num_rows() {
            let mut cells = Vec::with_capacity(types.len());
            for (col, ty) in types.iter().enumerate() {
                let array = batch.column(col);
                let text = if is_sparse_type(ty) {
                    parquet_sparse_text(array.as_ref(), row)
                } else {
                    parquet_cell_text(array.as_ref(), row)
                };
                cells.push(match text {
                    Some(text) => Literal::Str(text),
                    None => Literal::Null,
                });
            }
            rows.push(cells);
        }
        Ok(rows)
    }
}

/// One Arrow cell as the text the engine stores: scalars as their literal, a
/// list (fixed-size or not) as `[a,b,...]`, recursively.
fn parquet_cell_text(array: &dyn arrow_array::Array, row: usize) -> Option<String> {
    use arrow_array::*;
    use arrow_schema::DataType;
    if array.is_null(row) {
        return None;
    }
    match array.data_type() {
        DataType::FixedSizeList(_, _) => {
            let any = array.as_any();
            let list = any.downcast_ref::<FixedSizeListArray>()?;
            parquet_list_text(list.value(row).as_ref())
        }
        DataType::List(_) => {
            let any = array.as_any();
            let list = any.downcast_ref::<ListArray>()?;
            parquet_list_text(list.value(row).as_ref())
        }
        other => parquet_scalar_cell_text(array, row, other),
    }
}

fn parquet_scalar_cell_text(
    array: &dyn arrow_array::Array,
    row: usize,
    data_type: &arrow_schema::DataType,
) -> Option<String> {
    use arrow_array::*;
    use arrow_schema::DataType;
    let any = array.as_any();
    match data_type {
        DataType::Boolean => Some(any.downcast_ref::<BooleanArray>()?.value(row).to_string()),
        DataType::Int8 => Some(any.downcast_ref::<Int8Array>()?.value(row).to_string()),
        DataType::Int16 => Some(any.downcast_ref::<Int16Array>()?.value(row).to_string()),
        DataType::Int32 => Some(any.downcast_ref::<Int32Array>()?.value(row).to_string()),
        DataType::Int64 => Some(any.downcast_ref::<Int64Array>()?.value(row).to_string()),
        DataType::UInt8 => Some(any.downcast_ref::<UInt8Array>()?.value(row).to_string()),
        DataType::UInt16 => Some(any.downcast_ref::<UInt16Array>()?.value(row).to_string()),
        DataType::UInt32 => Some(any.downcast_ref::<UInt32Array>()?.value(row).to_string()),
        DataType::UInt64 => Some(any.downcast_ref::<UInt64Array>()?.value(row).to_string()),
        DataType::Float32 => Some(fmt_f32_cpp(any.downcast_ref::<Float32Array>()?.value(row))),
        DataType::Float64 => Some(fmt_f64_cpp(any.downcast_ref::<Float64Array>()?.value(row))),
        DataType::Utf8 => Some(any.downcast_ref::<StringArray>()?.value(row).to_string()),
        DataType::LargeUtf8 => Some(
            any.downcast_ref::<LargeStringArray>()?
                .value(row)
                .to_string(),
        ),
        _ => None,
    }
}

fn parquet_list_text(values: &dyn arrow_array::Array) -> Option<String> {
    let mut parts = Vec::with_capacity(values.len());
    for i in 0..values.len() {
        parts.push(parquet_cell_text(values, i).unwrap_or_else(|| "null".to_string()));
    }
    Some(format!("[{}]", parts.join(",")))
}

/// A sparse cell is a struct of two parallel lists (`index`, `value`); the
/// engine stores it as `[i:v,...]` with the values at six decimals, the form
/// `SparseT::ToString` prints (`%.6f` of the f32, which is why the value is
/// taken as a float here and not from its text).
fn parquet_sparse_text(array: &dyn arrow_array::Array, row: usize) -> Option<String> {
    use arrow_array::StructArray;
    if array.is_null(row) {
        return None;
    }
    // Our own export writes the sparse literal as text; the reference's
    // writes the struct. Both are accepted.
    let Some(fields) = array.as_any().downcast_ref::<StructArray>() else {
        return parquet_cell_text(array, row);
    };
    let indices = parquet_int_list(fields.column_by_name("index")?.as_ref(), row)?;
    let values = parquet_float_list(fields.column_by_name("value")?.as_ref(), row)?;
    if indices.len() != values.len() {
        return None;
    }
    let parts: Vec<String> = indices
        .iter()
        .zip(values.iter())
        .map(|(i, v)| format!("{i}:{v:.6}"))
        .collect();
    Some(format!("[{}]", parts.join(",")))
}

/// The integers of one list cell (`sparse.index`).
fn parquet_int_list(array: &dyn arrow_array::Array, row: usize) -> Option<Vec<i64>> {
    let values = parquet_list_values(array, row)?;
    let mut out = Vec::with_capacity(values.len());
    for i in 0..values.len() {
        out.push(parquet_cell_text(values.as_ref(), i)?.parse().ok()?);
    }
    Some(out)
}

/// The floats of one list cell (`sparse.value`).
fn parquet_float_list(array: &dyn arrow_array::Array, row: usize) -> Option<Vec<f64>> {
    use arrow_array::{Float32Array, Float64Array};
    let values = parquet_list_values(array, row)?;
    let mut out = Vec::with_capacity(values.len());
    for i in 0..values.len() {
        if values.is_null(i) {
            out.push(0.0);
            continue;
        }
        let any = values.as_any();
        if let Some(v) = any.downcast_ref::<Float32Array>() {
            out.push(f64::from(v.value(i)));
        } else if let Some(v) = any.downcast_ref::<Float64Array>() {
            out.push(v.value(i));
        } else {
            out.push(parquet_cell_text(values.as_ref(), i)?.parse().ok()?);
        }
    }
    Some(out)
}

fn parquet_list_values(
    array: &dyn arrow_array::Array,
    row: usize,
) -> Option<arrow_array::ArrayRef> {
    use arrow_array::{FixedSizeListArray, ListArray};
    let any = array.as_any();
    if let Some(list) = any.downcast_ref::<FixedSizeListArray>() {
        return Some(list.value(row));
    }
    any.downcast_ref::<ListArray>()?.value(row).into()
}

/// Whether a file column's Arrow type is the one the table's column declares
/// (`CheckParquetColumns`). A compound column also accepts `Utf8`: that is the
/// literal text this engine's own export writes.
fn parquet_type_matches(file: &arrow_schema::DataType, type_text: &str) -> bool {
    let upper = type_text.trim().to_ascii_uppercase();
    let head = super::export::type_head(&upper);
    let dim = type_dim(&upper).unwrap_or(0);
    match head {
        "BOOLEAN" | "BOOL" | "TINYINT" | "INT8" | "SMALLINT" | "INT16" | "INT" | "INTEGER"
        | "INT32" | "BIGINT" | "INT64" | "FLOAT" | "DOUBLE" | "VARCHAR" => {
            parquet_scalar_matches(file, head)
        }
        "EMBEDDING" | "VECTOR" => parquet_embedding_matches(file, dim),
        "MULTIVECTOR" | "TENSOR" => parquet_tensor_matches(file, dim),
        "TENSORARRAY" => parquet_tensor_array_matches(file, dim),
        "SPARSE" => parquet_sparse_matches(file, &upper),
        _ => true,
    }
}

fn parquet_scalar_matches(file: &arrow_schema::DataType, head: &str) -> bool {
    use arrow_schema::DataType;
    match head {
        "BOOLEAN" | "BOOL" => matches!(file, DataType::Boolean),
        "TINYINT" | "INT8" => matches!(file, DataType::Int8),
        "SMALLINT" | "INT16" => matches!(file, DataType::Int16),
        "INT" | "INTEGER" | "INT32" => matches!(file, DataType::Int32),
        "BIGINT" | "INT64" => matches!(file, DataType::Int64),
        "FLOAT" => matches!(file, DataType::Float32),
        "DOUBLE" => matches!(file, DataType::Float64),
        "VARCHAR" => matches!(file, DataType::Utf8 | DataType::LargeUtf8),
        _ => false,
    }
}

fn parquet_embedding_matches(file: &arrow_schema::DataType, dim: usize) -> bool {
    use arrow_schema::DataType;
    match file {
        DataType::Utf8 => true,
        DataType::FixedSizeList(_, size) => *size as usize == dim,
        DataType::List(_) => true,
        _ => false,
    }
}

fn parquet_tensor_matches(file: &arrow_schema::DataType, dim: usize) -> bool {
    use arrow_schema::DataType;
    match file {
        DataType::Utf8 => true,
        DataType::List(field) => fixed_list_dim(field.data_type()) == Some(dim),
        _ => false,
    }
}

fn parquet_tensor_array_matches(file: &arrow_schema::DataType, dim: usize) -> bool {
    use arrow_schema::DataType;
    match file {
        DataType::Utf8 => true,
        DataType::List(field) => match field.data_type() {
            DataType::List(inner) => fixed_list_dim(inner.data_type()) == Some(dim),
            _ => false,
        },
        _ => false,
    }
}

fn parquet_sparse_matches(file: &arrow_schema::DataType, type_text: &str) -> bool {
    use arrow_schema::DataType;
    // A sparse cell is `struct<index, value>`; the value list's element
    // type is the column's (`SPARSE(DOUBLE, …)` does not take a
    // `list<float>` file).
    match file {
        DataType::Utf8 => true,
        DataType::Struct(fields) => {
            let Some(value) = fields.iter().find(|f| f.name() == "value") else {
                return false;
            };
            let Some(elem) = list_elem(value.data_type()) else {
                return false;
            };
            *elem == parquet_scalar_type(sparse_value_type(type_text))
        }
        _ => false,
    }
}

fn fixed_list_dim(data_type: &arrow_schema::DataType) -> Option<usize> {
    match data_type {
        arrow_schema::DataType::FixedSizeList(_, size) => Some(*size as usize),
        _ => None,
    }
}

/// The Arrow type of a scalar type name (`FLOAT` -> `Float32`), used to check
/// the element type a compound column declares.
fn parquet_scalar_type(type_text: &str) -> arrow_schema::DataType {
    use arrow_schema::DataType;
    let upper = type_text.trim().to_ascii_uppercase();
    super::export::arrow_scalar_type(super::export::type_head(&upper)).unwrap_or(DataType::Utf8)
}

fn list_elem(data_type: &arrow_schema::DataType) -> Option<&arrow_schema::DataType> {
    match data_type {
        arrow_schema::DataType::List(field) => Some(field.data_type()),
        _ => None,
    }
}

/// The value type of a `SPARSE(<value>, <index>, <dim>)` declaration.
fn sparse_value_type(type_text: &str) -> &str {
    type_text
        .split_once('(')
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.split(',').next())
        .unwrap_or("")
        .trim()
}

/// [`Engine::stage_import`]'s guard: clears the table's import marker on drop,
/// including an early return from the staging loop.
///
/// It also **undoes the index hooks** of a statement that failed: the staging
/// loop feeds every index batch by batch while it reads the file and only
/// commits at the end (`NewTxn::Import` is one transaction), so a cell that
/// turns invalid past the first batch would otherwise leave postings for rows
/// no block holds - and the next dump would write them into a chunk. The rows
/// are recorded as they are staged ([`ImportStaging::note`]) and removed here
/// unless the statement committed.
struct ImportStaging<'a> {
    engine: &'a Engine,
    key: String,
    table: String,
    root: std::path::PathBuf,
    cursor: Option<ImportCursor>,
    row_counter: Option<(u32, u32, bool)>,
    segments: Vec<u32>,
    batches: Vec<usize>,
    /// Rows the staging loop handed to the index hooks.
    staged: Vec<usize>,
    /// Set once the import has committed: its rows are real then.
    committed: bool,
}

impl ImportStaging<'_> {
    /// Records rows this staging loop has just indexed.
    fn note(&mut self, seqs: impl IntoIterator<Item = usize>) {
        self.staged.extend(seqs);
    }

    /// The statement committed; its index entries must stay.
    fn committed(&mut self) {
        self.committed = true;
    }
}

impl Drop for ImportStaging<'_> {
    fn drop(&mut self) {
        if !self.committed && !self.staged.is_empty() {
            self.engine.rollback_index_rows(&self.table, &self.staged);
        }
        if let Some(entry) = self.engine.tables.lock().unwrap().get_mut(&self.key) {
            if !self.committed {
                entry.row_counter = self.row_counter;
            }
            entry.staging_imports = entry.staging_imports.saturating_sub(1);
        }
    }
}

/// The cell text of a one-column embedding row, from its block-file bytes.
///
/// The inverse of what `next_slot` builds: `push_embedding_element` wrote
/// `dim` elements, and this renders them the way `encode_cell_stored` would
/// have (`[a,b,c]`, each `f32` in its shortest round-tripping form). Only the
/// rows that reach the append buffer need it.
fn slot_to_cell_text(types: &[String], slots: &[Option<Vec<u8>>]) -> String {
    let (Some(Some(slot)), Some(ty)) = (slots.first(), types.first()) else {
        return String::new();
    };
    // A scalar fixed-width column: the slot *is* the value, little-endian.
    if let Some(column_type) = crate::blocks::column_type_of(ty) {
        let width = slot.len();
        if let Some(value) = crate::blocks::decode_scalar_value(column_type, width, slot, 0) {
            return crate::blocks::mirror_cell_text(&value);
        }
        if column_type == 0 {
            return (slot.first().copied().unwrap_or(0) != 0).to_string();
        }
    }
    let Some((dim, elem)) = crate::blocks::embedding_shape(ty) else {
        return String::from_utf8_lossy(slot).into_owned();
    };
    let width = storage::definition::format::embedding_size(elem, 1).max(1);
    let mut vals: Vec<String> = Vec::with_capacity(dim);
    for i in 0..dim {
        let at = i * width;
        let Some(bytes) = slot.get(at..at + width) else {
            break;
        };
        let Some(v) = storage::definition::format::read_embedding_element(bytes, elem) else {
            break;
        };
        vals.push(if elem == 6 {
            fmt_f32_cpp(v as f32)
        } else {
            crate::engine::state::fmt_f64_cpp(v)
        });
    }
    format!("[{}]", vals.join(","))
}

/// One record at a time out of an `fvecs`/`bvecs` file.
///
/// The caller stages a batch, commits its block and asks for the next one, so
/// the whole file is never resident.
pub(crate) struct BinaryVectorReader {
    inner: tokio::io::BufReader<tokio::fs::File>,
    declared: usize,
    elem_width: usize,
    path: std::path::PathBuf,
}

impl BinaryVectorReader {
    /// The next record as both its literal row and its block-file bytes.
    ///
    /// One read, two forms, so they cannot drift apart. The text is what the
    /// append buffer and every reader use; the slot is what the block file
    /// stores, and a complete block is written from it without ever going
    /// through `Value` or `encode_value_with_shape`.
    async fn next_slot(&mut self) -> Result<Option<Vec<Option<Vec<u8>>>>> {
        use tokio::io::AsyncReadExt;
        let BinaryVectorReader {
            inner,
            declared,
            elem_width,
            path,
        } = self;
        let reader = inner;
        let mut header = [0u8; 4];
        match reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(Error::io(path.as_path(), e)),
        }
        let dim = i32::from_le_bytes(header);
        let Ok(dim) = usize::try_from(dim) else {
            return Err(Error::Invalid(
                "import: the vector file has a negative dimension".into(),
            ));
        };
        if dim == 0 {
            return Err(Error::Invalid(
                "import: the vector file is truncated".into(),
            ));
        }
        if *declared != 0 && *declared != dim {
            return Err(Error::Invalid(format!(
                "import: the file's dimension ({dim}) does not match the column's ({})",
                declared
            )));
        }
        let mut record = vec![0u8; dim * *elem_width];
        reader
            .read_exact(&mut record)
            .await
            .map_err(|_| Error::Invalid("import: the vector file is truncated".into()))?;
        let element_type = if *elem_width == 4 { 6 } else { 1 };
        let mut slot = Vec::with_capacity(storage::definition::format::embedding_size(
            element_type,
            dim,
        ));
        for i in 0..dim {
            let at = i * *elem_width;
            let value = if *elem_width == 4 {
                f64::from(f32::from_le_bytes(
                    record[at..at + 4].try_into().expect("4 bytes"),
                ))
            } else {
                f64::from(record[at])
            };
            storage::definition::format::push_embedding_element(&mut slot, element_type, value);
        }
        Ok(Some(vec![Some(slot)]))
    }
}

#[cfg(test)]
#[path = "import_tests_ut.rs"]
mod tests;
