use std::sync::Arc;

use catalog::value_format::{column_def_bytes, column_def_from_bytes};
use storage::catalog_format::table_column_prefix;

use super::*;
use crate::{Engine, QueryResult};

#[tokio::test]
async fn catalogs_expose_constraints_in_a_reopened_legacy_layout() {
    let scratch =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
    std::fs::create_dir_all(&scratch).unwrap();
    let directory = tempfile::Builder::new()
        .prefix("legacy-constraints-")
        .tempdir_in(scratch)
        .unwrap();
    {
        let engine = Engine::open_async(directory.path(), Default::default())
            .await
            .unwrap();
        engine
            .execute("CREATE TABLE legacy_metadata (id INT, email VARCHAR); FLUSH DATA")
            .await
            .unwrap();
        let qualified = "default_db.legacy_metadata";
        let meta = engine.table_meta(qualified).unwrap();
        let db_id = engine.database_id_of(qualified).to_string();
        let store = engine.storage.catalog.store();
        let records = store
            .scan_prefix(table_column_prefix(&db_id, &meta.id.to_string()).as_bytes())
            .unwrap();
        assert_eq!(records.len(), 2);
        // Load the actual persisted ColumnDef encoding used by older
        // directories, including constraints that the Rust SQL DDL does
        // not create itself.
        for (key, bytes) in records {
            let mut column = column_def_from_bytes(&bytes).unwrap();
            column.constraints.push(if column.column_name == "id" {
                ConstraintType::PrimaryKey
            } else {
                ConstraintType::Unique
            } as i64);
            store.put(&key, &column_def_bytes(&column)).unwrap();
        }
        store.flush().unwrap();
    }
    let engine = Arc::new(
        Engine::open_async(directory.path(), Default::default())
            .await
            .unwrap(),
    );
    let session = engine.open_session("default_db");
    let query = async |sql: &str| {
        let plan = engine
            .prepare_postgres(session, sql.to_owned(), &[], None)
            .await
            .unwrap();
        let QueryResult::Rows { rows, .. } = engine
            .execute_postgres(session, &plan, &[], None)
            .await
            .unwrap()
        else {
            panic!("expected catalog rows");
        };
        rows.rows()
    };
    assert_eq!(query("SELECT tc.constraint_type, kcu.column_name \
            FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu \
            ON tc.constraint_name = kcu.constraint_name AND tc.table_catalog = kcu.table_catalog \
            WHERE tc.table_name = 'legacy_metadata' ORDER BY tc.constraint_type").await,
            [vec![Value::Str("PRIMARY KEY".into()), Value::Str("id".into())],
             vec![Value::Str("UNIQUE".into()), Value::Str("email".into())]]);
    assert_eq!(
        query(
            "SELECT conname, conkey[1] FROM pg_constraint \
            WHERE conrelid = 'public.legacy_metadata'::regclass ORDER BY conname"
        )
        .await,
        [
            vec![
                Value::Str("legacy_metadata_email_key".into()),
                Value::Int(2)
            ],
            vec![Value::Str("legacy_metadata_pkey".into()), Value::Int(1)]
        ]
    );
    assert_eq!(query("SELECT attnotnull FROM pg_attribute WHERE attrelid = 'public.legacy_metadata'::regclass AND attname = 'id'").await,
            [vec![Value::Bool(true)]]);
}
