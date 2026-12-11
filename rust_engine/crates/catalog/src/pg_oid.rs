// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use common::{Error, Result};
use storage::PG_OID_PREFIX;

use crate::Catalog;

// PostgreSQL's FirstNormalObjectId. Built-in objects and types keep their
// PostgreSQL identities in the virtual catalogs.
const FIRST_USER_OID: u32 = 16_384;
const LAST_OID_KEY: &[u8] = b"pg_oid|last";

/// Native identities used by the PostgreSQL compatibility catalog. Table IDs
/// are scoped to a database, and index and column IDs are scoped to a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgObject {
    Database(u64),
    Table(u64, u64),
    Index(u64, u64, u64),
    ColumnDefault(u64, u64, u64),
    PrimaryKey(u64, u64),
    Unique(u64, u64, u64),
}

impl PgObject {
    fn key(self) -> Vec<u8> {
        let suffix = match self {
            Self::Database(db) => format!("db|{db}"),
            Self::Table(db, table) => format!("table|{db}|{table}"),
            Self::Index(db, table, index) => format!("index|{db}|{table}|{index}"),
            Self::ColumnDefault(db, table, column) => format!("default|{db}|{table}|{column}"),
            Self::PrimaryKey(db, table) => format!("primary|{db}|{table}"),
            Self::Unique(db, table, column) => format!("unique|{db}|{table}|{column}"),
        };
        let mut key = PG_OID_PREFIX.to_vec();
        key.extend(suffix.as_bytes());
        key
    }
}

impl Catalog {
    /// Gets or allocates OIDs in input order for committed catalog objects.
    /// The caller runs this synchronous catalog operation on the blocking pool.
    pub fn postgres_oids(&self, objects: &[PgObject]) -> Result<Vec<u32>> {
        if objects.is_empty() {
            return Ok(Vec::new());
        }
        let _guard = self.store.read_modify_write_lock().lock().unwrap();
        let mut last_oid = self
            .store
            .get(LAST_OID_KEY)?
            .map(decode_oid)
            .transpose()?
            .unwrap_or(FIRST_USER_OID - 1);
        let mut allocated = std::collections::HashMap::new();
        let mut oids = Vec::with_capacity(objects.len());
        for object in objects {
            let key = object.key();
            let oid = if let Some(oid) = allocated.get(&key) {
                *oid
            } else if let Some(bytes) = self.store.get(&key)? {
                let oid = decode_oid(bytes)?;
                if oid > last_oid {
                    return Err(invalid_oid());
                }
                oid
            } else {
                last_oid = last_oid
                    .checked_add(1)
                    .ok_or_else(|| Error::ResourceLimit("PostgreSQL OIDs exhausted".into()))?;
                allocated.insert(key, last_oid);
                last_oid
            };
            oids.push(oid);
        }
        if !allocated.is_empty() {
            let writes: Vec<_> = allocated
                .into_iter()
                .chain([(LAST_OID_KEY.to_vec(), last_oid)])
                .map(|(key, oid)| (key, oid.to_be_bytes().to_vec()))
                .collect();
            // Commit the counter and all mappings together before publishing an OID.
            self.store.atomic_write(&writes)?;
        }
        Ok(oids)
    }
}

fn decode_oid(bytes: Vec<u8>) -> Result<u32> {
    let oid = u32::from_be_bytes(bytes.as_slice().try_into().map_err(|_| invalid_oid())?);
    if oid < FIRST_USER_OID {
        return Err(invalid_oid());
    }
    Ok(oid)
}

fn invalid_oid() -> Error {
    Error::Catalog("invalid PostgreSQL OID mapping".into())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn postgres_oids_preserve_native_catalog_and_full_identity_across_reopen() {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
        std::fs::create_dir_all(&scratch).unwrap();
        let directory = tempfile::Builder::new()
            .prefix("catalog-oids-")
            .tempdir_in(scratch)
            .unwrap();
        let catalog = Catalog::open(directory.path()).unwrap();
        catalog.create_database("default_db", true).unwrap();
        catalog
            .create_table("default_db.sample", &["id".into()])
            .unwrap();
        let objects = [
            PgObject::Database(1),
            PgObject::Table(1, 1),
            PgObject::Table(2, 1),
            PgObject::Table(1, (1 << 32) | 1),
            PgObject::Index(1, 1, 1),
            PgObject::ColumnDefault(1, 1, 1),
        ];
        let native = catalog.store().scan_prefix(b"catalog|").unwrap();
        let assigned = catalog.postgres_oids(&objects).unwrap();
        assert_eq!(
            assigned,
            (FIRST_USER_OID..FIRST_USER_OID + 6).collect::<Vec<_>>()
        );
        assert_eq!(
            catalog.postgres_oids(&[objects[1]; 2]).unwrap(),
            vec![assigned[1]; 2]
        );
        assert_eq!(catalog.store().scan_prefix(b"catalog|").unwrap(), native);
        let first = Catalog::with_store(catalog.store().clone());
        let second = Catalog::with_store(catalog.store().clone());
        let barrier = std::sync::Barrier::new(2);
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(|| {
                barrier.wait();
                first.postgres_oids(&[PgObject::Database(30)]).unwrap()[0]
            });
            barrier.wait();
            let right = second.postgres_oids(&[PgObject::Database(40)]).unwrap()[0];
            (left.join().unwrap(), right)
        });
        assert_ne!(left, right);
        drop((first, second));
        catalog.store().flush().unwrap();
        drop(catalog);

        let reopened = Catalog::open(directory.path()).unwrap();
        assert_eq!(reopened.postgres_oids(&objects).unwrap(), assigned);
        assert_eq!(reopened.store().scan_prefix(b"catalog|").unwrap(), native);
        assert!(reopened
            .get_table_by_name("default_db.sample")
            .unwrap()
            .is_some());

        let new = PgObject::Table(1, 2);
        assert_eq!(
            reopened.postgres_oids(&[new, new]).unwrap(),
            vec![FIRST_USER_OID + 8; 2]
        );
    }
}
