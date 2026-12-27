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
