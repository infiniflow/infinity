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

//! Paged catalog and directory cleanup for the admitted cleanup transaction.

use super::*;

/// Ordered pages keep a catalog scan off the runtime and bound each RocksDB
/// iterator's lifetime. The cursor is a key, so deleting a page cannot skip
/// the first key of the next page.
struct CleanupScan {
    store: Arc<dyn MetaStore>,
    prefix: Vec<u8>,
    start: Option<Vec<u8>>,
    page: std::vec::IntoIter<(Vec<u8>, Vec<u8>)>,
}

impl CleanupScan {
    const LIMIT: usize = 256;

    fn new(store: &Arc<dyn MetaStore>, prefix: &str) -> Self {
        let prefix = prefix.as_bytes().to_vec();
        Self {
            store: store.clone(),
            start: Some(prefix.clone()),
            prefix,
            page: Default::default(),
        }
    }

    async fn next_page(&mut self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(start) = self.start.take() else {
            return Ok(Vec::new());
        };
        let store = self.store.clone();
        let prefix = self.prefix.clone();
        let page = crate::scheduler::scheduler()
            .spawn_blocking(move || store.scan_prefix_page(&prefix, &start, Self::LIMIT))
            .await?;
        if page.len() == Self::LIMIT {
            let mut next = page.last().unwrap().0.clone();
            next.push(0);
            self.start = Some(next);
        }
        Ok(page)
    }

    async fn next(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if self.page.len() == 0 {
            self.page = self.next_page().await?.into_iter();
        }
        Ok(self.page.next())
    }
}

async fn delete_keys(store: &Arc<dyn MetaStore>, keys: Vec<Vec<u8>>) -> Result<()> {
    let store = store.clone();
    crate::scheduler::scheduler()
        .spawn_blocking(move || {
            let batch: Vec<_> = keys.into_iter().map(|key| (key, None)).collect();
            store.atomic_batch(&batch)
        })
        .await
}

/// Delete children first. The owning drop marker stays available for retry
/// until the last page succeeds and its catalog record is removed with it.
async fn purge_prefix(store: &Arc<dyn MetaStore>, prefix: &str) -> Result<()> {
    let mut scan = CleanupScan::new(store, prefix);
    loop {
        let page = scan.next_page().await?;
        if page.is_empty() {
            return Ok(());
        }
        delete_keys(store, page.into_iter().map(|(key, _)| key).collect()).await?;
    }
}

async fn remove_cleanup_tree(path: PathBuf) {
    if let Err(error) = remove_cleanup_tree_inner(&path).await {
        common::log_warn!("remove {}: {error}", path.display());
    }
}

async fn remove_cleanup_tree_inner(path: &Path) -> std::io::Result<()> {
    let store = storage::chunk_store::chunk_store();
    let scheduler = crate::scheduler::scheduler();
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => {
            // Tokio has no portable directory sync after removing the tree.
            let removed = path.to_owned();
            scheduler
                .spawn_blocking(move || storage::format::sync_parent(&removed))
                .await?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if !store.is_local() {
        // A missing local cache can still have persistent object mappings.
        // Each successful batch consumes its keys before the next seek.
        loop {
            let backend = Arc::clone(&store);
            let dir = path.to_owned();
            let more = scheduler
                .spawn_blocking(move || backend.remove_persisted_page(&dir, CleanupScan::LIMIT))
                .await?;
            if !more {
                break;
            }
        }
    }
    Ok(())
}

async fn remove_named_fulltext(fulltext: &Path, db_name: &str, table: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(fulltext).await else {
        return;
    };
    let qualified = format!("{db_name}.{table}#");
    let bare = format!("{table}#");
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(&qualified) || name.starts_with(&bare) {
            remove_cleanup_tree(entry.path()).await;
        }
    }
}

impl Engine {
    /// Keep one reclamation horizon for the entire pass, including every page.
    pub(super) async fn reclaim_deprecated_segments(&self, checkpoint: TxnTimeStamp) -> Result<()> {
        let oldest = self.txn.oldest_alive_ts();
        let horizon = match (oldest, checkpoint) {
            (0, 0) => u64::MAX,
            (0, c) => c,
            (o, 0) => o,
            (o, c) => o.min(c),
        };
        self.reclaim_dropped_entities(horizon).await?;
        let store = self.storage.catalog.store();
        // Markers left after the first pass protect entities still visible to
        // older readers or replay. A dropped database protects its tables too.
        let mut pending_dbs = std::collections::HashSet::new();
        let mut pending = std::collections::HashSet::new();
        let mut db_drops = CleanupScan::new(store, "drop|db|");
        while let Some((key, _)) = db_drops.next().await? {
            if let Some(id) = String::from_utf8_lossy(&key).rsplit('/').next() {
                pending_dbs.insert(id.to_owned());
            }
        }
        let mut drops = CleanupScan::new(store, "drop|tbl|");
        while let Some((key, _)) = drops.next().await? {
            let text = String::from_utf8_lossy(&key);
            let parts: Vec<_> = text["drop|tbl|".len()..].split('/').collect();
            if let [db, _, _, table] = parts.as_slice() {
                pending.insert((db.to_string(), table.to_string()));
            }
        }
        // Walk the IDs directly. Loading all TableMeta records would read every
        // column of every table just to discover which directories are live.
        // Collect possible orphans before scanning records. Directories created
        // after the scan starts must never be swept using stale catalog IDs.
        let mut orphans = self.table_directories().await;
        let mut live = std::collections::HashSet::new();
        let mut tables = CleanupScan::new(store, "catalog|tbl|");
        while let Some((key, value)) = tables.next().await? {
            let text = String::from_utf8_lossy(&key);
            let Some(db) = text.split('|').nth(2) else {
                continue;
            };
            let table = String::from_utf8_lossy(&value).into_owned();
            let id = (db.to_owned(), table);
            orphans.remove(&id);
            live.insert(id);
        }
        let mut segments = CleanupScan::new(store, "drop|seg|");
        while let Some((key, _)) = segments.next().await? {
            let text = String::from_utf8_lossy(&key);
            let parts: Vec<_> = text["drop|seg|".len()..].split('/').collect();
            let [db, table, segment] = parts.as_slice() else {
                continue;
            };
            let id = (db.to_string(), table.to_string());
            if !live.contains(&id) || pending.contains(&id) || pending_dbs.contains(*db) {
                continue;
            }
            let Ok(segment) = segment.parse::<u32>() else {
                continue;
            };
            if let (Ok(db), Ok(table)) = (db.parse(), table.parse()) {
                if self.deferred_import_segments(db, table).contains(&segment) {
                    continue;
                }
            }
            self.reclaim_segment(db, table, segment).await?;
        }
        // Include markers whose name record has already disappeared.
        for (id, path) in orphans {
            if !pending.contains(&id) {
                remove_cleanup_tree(path).await;
            }
        }
        // A missing frame cannot establish that a column drop is durable.
        // Keep the same checkpoint/reader horizon across every marker page.
        // Patch cells of a segment no longer live are stale too: the rows
        // were renumbered into a new segment whose blocks hold the cells.
        self.prune_retired_patch_cells();
        self.reclaim_dropped_block_columns(checkpoint.min(horizon))
            .await
    }

    async fn reclaim_segment(&self, db: &str, table: &str, segment: u32) -> Result<()> {
        let store = self.storage.catalog.store();
        let root = self.blocks_root().join(format!("db_{db}/tbl_{table}"));
        for prefix in ["catalog|blk", "seg", "blk"] {
            purge_prefix(store, &format!("{prefix}|{db}|{table}|{segment}|")).await?;
        }
        let mut indexes = CleanupScan::new(
            store,
            &storage::catalog_format::catalog_table_index_prefix(db, table),
        );
        while let Some((_, value)) = indexes.next().await? {
            let Ok(index) = String::from_utf8_lossy(&value).parse::<u64>() else {
                continue;
            };
            purge_prefix(store, &format!("idx_chunk|{db}|{table}|{index}|{segment}|")).await?;
            let marker = catalog::layout::dropped_index_segment_key(db, table, index, segment);
            delete_keys(store, vec![marker.into_bytes()]).await?;
            remove_cleanup_tree(root.join(format!("idx_{index}/seg_{segment}"))).await;
        }
        let record = storage::catalog_format::catalog_segment_key(db, table, segment);
        let marker = catalog::layout::dropped_segment_key(db, table, segment);
        delete_keys(store, vec![record.into_bytes(), marker.into_bytes()]).await?;
        remove_cleanup_tree(root.join(format!("seg_{segment}"))).await;
        Ok(())
    }

    async fn table_directories(&self) -> HashMap<(String, String), PathBuf> {
        let mut paths = HashMap::new();
        let Ok(mut dbs) = tokio::fs::read_dir(self.blocks_root()).await else {
            return paths;
        };
        while let Ok(Some(db)) = dbs.next_entry().await {
            let name = db.file_name();
            let Some(db_id) = name.to_str().and_then(|s| s.strip_prefix("db_")) else {
                continue;
            };
            let Ok(mut tables) = tokio::fs::read_dir(db.path()).await else {
                continue;
            };
            while let Ok(Some(tbl)) = tables.next_entry().await {
                let name = tbl.file_name();
                let Some(table_id) = name.to_str().and_then(|s| s.strip_prefix("tbl_")) else {
                    continue;
                };
                paths.insert((db_id.to_owned(), table_id.to_owned()), tbl.path());
            }
        }
        paths
    }

    async fn remove_entity(&self, rel: String) {
        remove_cleanup_tree(self.blocks_root().join(&rel)).await;
        let manifests = self.dir.join("fulltext").join("manifests").join(rel);
        if tokio::fs::try_exists(&manifests).await.unwrap_or(false) {
            remove_cleanup_tree(manifests).await;
        }
    }

    pub(super) async fn reclaim_dropped_entities(&self, visible_ts: u64) -> Result<()> {
        let store = self.storage.catalog.store();
        let fulltext = self.dir.join("fulltext");
        let reclaimable = |value: &[u8]| -> bool {
            let ts = String::from_utf8_lossy(value).parse::<u64>().unwrap_or(0);
            // A marker whose value is not a timestamp (`0` from the parse
            // failure) is left alone: guessing would reclaim something a reader
            // might still hold.
            ts != 0 && ts <= visible_ts
        };

        // `drop|db|{name}/{create_ts}/{db_id}`
        let mut markers = CleanupScan::new(store, "drop|db|");
        while let Some((key, value)) = markers.next().await? {
            if !reclaimable(&value) {
                continue;
            }
            let text = String::from_utf8_lossy(&key).to_string();
            let Some(rest) = text.strip_prefix("drop|db|") else {
                continue;
            };
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() != 3 {
                continue;
            }
            let (name, create_ts, db_id) = (parts[0], parts[1], parts[2]);
            // `NewCatalog::CleanDB` walks the database's tables and cleans each
            // one, then takes the database's own record and tag away.
            let mut tables = CleanupScan::new(store, &format!("catalog|tbl|{db_id}|"));
            while let Some((tk, tv)) = tables.next().await? {
                let table_id = String::from_utf8_lossy(&tv).to_string();
                // The table's name-based full-text directories are named from
                // `<db>.<table>#<index_id>`, and this loop is their only chance:
                // it deletes the `catalog|tbl|` records the per-table sweep
                // below would need to resolve the name. The database name is in
                // the marker itself, so nothing has to be looked up.
                if let Some(table_name) = String::from_utf8_lossy(&tk).split('|').nth(3) {
                    remove_named_fulltext(&fulltext, name, table_name).await;
                }
                self.purge_table_records(store, db_id, &table_id).await?;
                delete_keys(store, vec![tk]).await?;
            }
            for prefix in [
                format!("drop|tbl|{db_id}/"),
                format!("drop|idx|{db_id}/"),
                format!("db|{db_id}|"),
            ] {
                purge_prefix(store, &prefix).await?;
            }
            let mut keys = vec![key];
            keys.push(
                storage::catalog_format::catalog_db_key(name, create_ts.parse().unwrap_or(0))
                    .into_bytes(),
            );
            delete_keys(store, keys).await?;
            self.remove_entity(format!("db_{db_id}")).await;
        }

        // `drop|tbl|{db_id}/{name}/{create_ts}/{table_id}`
        let mut databases = HashMap::new();
        let mut db_records = CleanupScan::new(store, "catalog|db|");
        while let Some((key, value)) = db_records.next().await? {
            if let Some(name) = String::from_utf8_lossy(&key).split('|').nth(2) {
                databases.insert(String::from_utf8_lossy(&value).to_string(), name.to_owned());
            }
        }
        let mut markers = CleanupScan::new(store, "drop|tbl|");
        while let Some((key, value)) = markers.next().await? {
            if !reclaimable(&value) {
                continue;
            }
            let text = String::from_utf8_lossy(&key).to_string();
            let Some(rest) = text.strip_prefix("drop|tbl|") else {
                continue;
            };
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() != 4 {
                continue;
            }
            let (db_id, name, create_ts, table_id) = (parts[0], parts[1], parts[2], parts[3]);
            // The marker carries `db_id`; the directory's name uses the
            // database's **name**, so resolve it back first. `list_databases()`
            // hides a dropped database, so use the paged catalog records.
            let db_name = databases
                .get(db_id)
                .map(String::as_str)
                .unwrap_or("default_db");
            self.purge_table_records(store, db_id, table_id).await?;
            purge_prefix(store, &format!("drop|idx|{db_id}/{table_id}/")).await?;
            let mut keys = vec![key];
            keys.push(
                storage::catalog_format::catalog_table_key(
                    db_id,
                    name,
                    create_ts.parse().unwrap_or(0),
                )
                .into_bytes(),
            );
            delete_keys(store, keys).await?;
            self.remove_entity(format!("db_{db_id}/tbl_{table_id}"))
                .await;
            remove_named_fulltext(&fulltext, db_name, name).await;
        }

        // `drop|idx|{db_id}/{table_id}/{name}/{create_ts}/{index_id}`
        let mut markers = CleanupScan::new(store, "drop|idx|");
        while let Some((key, value)) = markers.next().await? {
            if !reclaimable(&value) {
                continue;
            }
            let text = String::from_utf8_lossy(&key).to_string();
            let Some(rest) = text.strip_prefix("drop|idx|") else {
                continue;
            };
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() != 5 {
                continue;
            }
            let (db_id, table_id, name, create_ts, index_id) =
                (parts[0], parts[1], parts[2], parts[3], parts[4]);
            for prefix in [
                format!("idx|{db_id}|{table_id}|{index_id}|"),
                format!("idx_seg|{db_id}|{table_id}|{index_id}|"),
                format!("idx_chunk|{db_id}|{table_id}|{index_id}|"),
                format!("drop|idx_seg|{db_id}/{table_id}/{index_id}/"),
            ] {
                purge_prefix(store, &prefix).await?;
            }
            // A newer index with the same name has its own creation timestamp.
            let record = storage::catalog_format::catalog_index_key(
                db_id,
                table_id,
                name,
                create_ts.parse().unwrap_or(0),
            );
            delete_keys(store, vec![record.into_bytes(), key]).await?;
            self.remove_entity(format!("db_{db_id}/tbl_{table_id}/idx_{index_id}"))
                .await;
        }
        Ok(())
    }

    /// Every record below `db_id`.`table_id`: the column definitions, the
    /// table's tags, the segment and block layer, and the indexes' records.
    ///
    /// This is what `TableMeta::UninitSet` + `NewCatalog::CleanTable` remove
    /// (`table_meta_impl.cpp:339`, `new_catalog_static_impl.cpp:578`). The
    /// table's own `catalog|tbl|…` record is the caller's - it is keyed by the
    /// table's *name*, not its id.
    async fn purge_table_records(
        &self,
        store: &Arc<dyn storage::MetaStore>,
        db_id: &str,
        table_id: &str,
    ) -> Result<()> {
        for prefix in [
            format!("tbl|col|{db_id}|{table_id}|"),
            format!("col|{db_id}|{table_id}|"),
            format!("tbl|{db_id}|{table_id}|"),
            format!("catalog|seg|{db_id}|{table_id}|"),
            format!("seg|{db_id}|{table_id}|"),
            format!("catalog|blk|{db_id}|{table_id}|"),
            format!("blk|{db_id}|{table_id}|"),
            format!("blk_col|{db_id}|{table_id}|"),
            format!("catalog|idx|{db_id}|{table_id}|"),
            format!("idx|{db_id}|{table_id}|"),
            format!("idx_seg|{db_id}|{table_id}|"),
            format!("idx_chunk|{db_id}|{table_id}|"),
            format!("drop|seg|{db_id}/{table_id}/"),
            format!("drop|idx_seg|{db_id}/{table_id}/"),
            format!("drop|blk_col|{db_id}/{table_id}/"),
            format!("drop|tbl_col|{db_id}/{table_id}/"),
        ] {
            purge_prefix(store, &prefix).await?;
        }
        Ok(())
    }

    async fn reclaim_dropped_block_columns(&self, horizon: u64) -> Result<()> {
        if horizon == 0 {
            return Ok(());
        }
        let mut markers = CleanupScan::new(self.storage.catalog.store(), "drop|blk_col|");
        loop {
            let mut page = markers.next_page().await?;
            if page.is_empty() {
                return Ok(());
            }
            // DROP COLUMN stamps the marker value with its commit timestamp.
            // A malformed value or a newer page must never authorize deletion.
            page.retain(|(_, value)| {
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some_and(|ts| ts > 0 && ts <= horizon)
            });
            if page.is_empty() {
                continue;
            }
            let engine = self.clone_owned();
            crate::scheduler::scheduler()
                .spawn_blocking(move || engine.remove_dropped_columns(page))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cleanup_resumes_after_a_deleted_page_without_skipping_keys() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/cleanup-pages");
        tokio::fs::create_dir_all(&root).await.unwrap();
        let dir = tempfile::tempdir_in(root).unwrap();
        let store: Arc<dyn MetaStore> =
            Arc::new(storage::RocksMetaStore::open(dir.path()).unwrap());
        let records: Vec<_> = (0..CleanupScan::LIMIT * 2 + 1)
            .map(|i| (format!("test|1|{i:04}").into_bytes(), vec![1]))
            .collect();
        store.atomic_write(&records).unwrap();
        store.put(b"test|10|keep", b"keep").unwrap();
        let mut scan = CleanupScan::new(&store, "test|1|");
        let page = scan.next_page().await.unwrap();
        assert_eq!(page.len(), CleanupScan::LIMIT);
        delete_keys(&store, page.into_iter().map(|(key, _)| key).collect())
            .await
            .unwrap();
        assert_eq!(
            scan.next().await.unwrap().unwrap(),
            records[CleanupScan::LIMIT]
        );
        // A retry starts at the beginning of the surviving prefix.
        purge_prefix(&store, "test|1|").await.unwrap();
        assert!(store.scan_prefix(b"test|1|").unwrap().is_empty());
        assert_eq!(store.get(b"test|10|keep").unwrap().unwrap(), b"keep");
    }
}
