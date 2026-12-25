use super::*;
use crate::layout::{BlockRecord, SegmentRecord, SegmentSet, CPP_MIRROR_TS, UNCOMMIT_TS};
use tempfile::tempdir;

fn cols(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// An index DDL that commits while a reader fills the index cache is in
/// the list the next reader gets.
///
/// The DDL runs as a statement runs it: its catalog method returns the
/// batch, then the commit applies it and calls `invalidate_table_indexes`
/// (`statements.rs`). The commit lands between the reader's scan and its
/// cache insert.
#[test]
fn an_index_ddl_committed_during_an_index_cache_fill_is_seen_by_the_next_reader() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Arc::new(Catalog::with_store(store));
    c.create_database("db2", false).unwrap();
    c.create_table("db2.t", &cols(&["id", "doc"])).unwrap();
    c.create_index_typed("a", "db2.t", "doc", "FULLTEXT", &[])
        .unwrap();
    let names = |c: &Catalog| {
        let mut names: Vec<String> = c
            .indexes_of_table("db2.t")
            .unwrap()
            .into_iter()
            .map(|im| im.name)
            .collect();
        names.sort();
        names
    };
    let commit_during_next_fill = |ddl: &dyn Fn(&Catalog) -> Result<()>| {
        let ((), batch) = c.capture(|| ddl(&c)).unwrap();
        let committer = Arc::clone(&c);
        AFTER_INDEX_SCAN.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                committer.stage(&batch).unwrap();
                committer.invalidate_table_indexes("db2.t");
            }))
        });
    };

    commit_during_next_fill(&|c| {
        c.create_index_typed("b", "db2.t", "doc", "FULLTEXT", &[])
            .map(|_| ())
    });
    assert_eq!(names(&c), ["a"], "the read the commit landed in");
    assert_eq!(names(&c), ["a", "b"], "the next reader");

    commit_during_next_fill(&|c| c.drop_index_on("db2.t", "a").map(|_| ()));
    assert_eq!(names(&c), ["a", "b"], "the read the commit landed in");
    assert_eq!(names(&c), ["b"], "the next reader after a drop");
}

/// The same with real threads and no hook: readers loop while index DDLs
/// commit as statements do, and the list cached at the end is the store's.
#[test]
fn an_index_list_cached_while_index_ddls_commit_matches_the_store() {
    let sorted = |mut names: Vec<String>| {
        names.sort();
        names
    };
    for _ in 0..20 {
        let dir = tempdir().unwrap();
        let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
        let c = Arc::new(Catalog::with_store(store));
        c.create_database("db2", false).unwrap();
        c.create_table("db2.t", &cols(&["id", "doc"])).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let c = Arc::clone(&c);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        c.indexes_of_table("db2.t").unwrap();
                    }
                })
            })
            .collect();
        let commit = |ddl: &dyn Fn() -> Result<()>| {
            let ((), batch) = c.capture(ddl).unwrap();
            c.stage(&batch).unwrap();
            c.invalidate_table_indexes("db2.t");
        };
        for i in 0..30 {
            let name = format!("i{i}");
            commit(&|| {
                c.create_index_typed(&name, "db2.t", "doc", "FULLTEXT", &[])
                    .map(|_| ())
            });
            if i % 3 == 0 {
                commit(&|| c.drop_index_on("db2.t", &name).map(|_| ()));
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
        let cached: Vec<String> = c
            .indexes_of_table("db2.t")
            .unwrap()
            .into_iter()
            .map(|im| im.name)
            .collect();
        let stored: Vec<String> = c
            .indexes_of_table_uncached("db2.t")
            .unwrap()
            .into_iter()
            .map(|im| im.name)
            .collect();
        assert_eq!(sorted(cached), sorted(stored));
    }
}

/// Two threads taking ids for one segment never get the same one.
///
/// This is what lets an index dump seal without excluding every other dump:
/// the old code read the highest id on disk and added one, so two seals of
/// one segment chose the same `chunk_{id}.idx` and one write replaced the
/// other - which is why `dump_index_transaction` needed the global
/// `flush_lock` in write mode (`docs/MAP_MANAGER_PLAN.md` §13.3).
/// `take_next_chunk_id` raises the counter under a lock and in one batch, so
/// the exclusion belongs here and not around the whole seal.
#[test]
fn concurrent_chunk_id_allocation_never_repeats() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Arc::new(Catalog::with_store(store));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let c = Arc::clone(&c);
        handles.push(std::thread::spawn(move || {
            let mut taken = Vec::new();
            for _ in 0..16 {
                taken.push(c.take_next_chunk_id("1", "1", 7, 0).unwrap());
            }
            taken
        }));
    }
    let mut all: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let count = all.len();
    all.sort_unstable();
    all.dedup();
    assert_eq!(
        all.len(),
        count,
        "two seals were handed the same chunk id: {all:?}"
    );
}

#[test]
fn cpp_only_catalog_writes_only_the_cpp_key_space() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Catalog::with_store(store.clone());
    c.create_database("db2", false).unwrap();
    let t = c
        .create_table_typed(
            "db2.t",
            &cols(&["id", "name"]),
            &[None, None],
            &[false, false],
            &["INT".to_string(), "VARCHAR".to_string()],
            &[None, None],
        )
        .unwrap();
    c.create_index_typed("i1", "db2.t", "name", "FULLTEXT", &[])
        .unwrap();

    // Reads come back from the C++ records.
    assert_eq!(c.list_databases().unwrap(), vec!["default_db", "db2"]);
    let got = c.get_table_by_name("db2.t").unwrap().unwrap();
    assert_eq!(got.id, t.id);
    assert_eq!(got.columns, cols(&["id", "name"]));
    assert_eq!(c.get_table(t.id).unwrap().unwrap().name, "db2.t");
    let indexes = c.list_indexes().unwrap();
    assert_eq!(indexes.len(), 1);
    assert_eq!(indexes[0].name, "i1");
    assert_eq!(indexes[0].column, "name");
    assert_eq!(indexes[0].index_type, "FULLTEXT");

    // Nothing native was left behind: the C++ key space is the sole catalog.
    for prefix in ["tbl:", "tblname:", "db:", "idx:", "__counter:table"] {
        assert!(
            store.scan_prefix(prefix.as_bytes()).unwrap().is_empty(),
            "native key prefix '{prefix}' is populated"
        );
    }
    // ... and it survives a reopen.
    let reopened = Catalog::with_store(store.clone());
    assert_eq!(reopened.list_tables().unwrap().len(), 1);
    assert_eq!(reopened.list_indexes().unwrap().len(), 1);

    // A drop is a marker, exactly as in the reference: the name stops
    // resolving, and the records it deprecated stay until `Cleanup`.
    assert!(reopened.drop_index("db2.t", "i1").unwrap().is_some());
    assert!(reopened.drop_index("db2.t", "i1").unwrap().is_none());
    assert!(reopened.drop_table("db2.t").unwrap());
    assert!(!reopened.drop_table("db2.t").unwrap());
    assert!(reopened.drop_database("db2", false).unwrap());
    assert_eq!(reopened.list_databases().unwrap(), vec!["default_db"]);
    assert!(reopened.list_tables().unwrap().is_empty());
    assert!(reopened.list_indexes().unwrap().is_empty());
    assert!(
        !store.scan_prefix(b"drop|idx|").unwrap().is_empty()
            && !store.scan_prefix(b"drop|tbl|").unwrap().is_empty()
            && !store.scan_prefix(b"drop|db|").unwrap().is_empty(),
        "each drop wrote its marker"
    );
    assert!(
        !store.scan_prefix(b"catalog|idx|").unwrap().is_empty(),
        "the deprecated records stay until Cleanup"
    );
    // ... and a **later** rewrite must not sweep them away: the records a
    // marker owns are still part of the directory the reference reads.
    let before: Vec<Vec<u8>> = ["catalog|tbl|", "tbl|", "tbl|col|", "catalog|idx|"]
        .iter()
        .flat_map(|p| store.scan_prefix(p.as_bytes()).unwrap())
        .map(|(k, _)| k)
        .collect();
    assert!(!before.is_empty(), "the dropped records are in the store");
    reopened.create_database("db3", false).unwrap();
    reopened.rewrite_layout(store.as_ref()).unwrap();
    for key in &before {
        assert!(
            store.get(key).unwrap().is_some(),
            "a layout rewrite deleted a deprecated record: {}",
            String::from_utf8_lossy(key)
        );
    }
}

/// A dropped database's name still resolves from its id, even though
/// `list_databases()` stops reporting it.
///
/// The dropped table's files are swept at `Cleanup`, which is exactly when
/// `list_databases()` no longer answers - and the directory name is
/// `<db>.<table>#<index_id>`.
#[test]
fn a_dropped_database_still_resolves_from_its_id() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Catalog::with_store(store.clone());
    c.create_database("tenant", false).unwrap();
    let (id, _) = crate::layout::db_record(store.as_ref(), "tenant")
        .unwrap()
        .expect("the database has a record");
    assert_eq!(
        c.database_name_of_id(id).unwrap().as_deref(),
        Some("tenant")
    );

    c.drop_database("tenant", false).unwrap();
    assert!(
        !c.list_databases().unwrap().iter().any(|d| d == "tenant"),
        "the drop must hide the name from list_databases"
    );
    assert_eq!(
        c.database_name_of_id(id).unwrap().as_deref(),
        Some("tenant"),
        "the record is still there until Cleanup, so the name must resolve"
    );
    // `default_db` has no record on a fresh directory; id 0 is it.
    assert_eq!(
        c.database_name_of_id(0).unwrap().as_deref(),
        Some("default_db")
    );
    assert_eq!(c.database_name_of_id(9999).unwrap(), None);
}

/// The per-table lookup answers exactly what filtering list_indexes
/// answers, and a DDL invalidates it.
/// A warm per-table lookup answers without touching the store: the point
/// of the index cache (plan 4.1: the hot paths call this per table, per
/// batch, per index).
#[test]
fn a_warm_index_lookup_does_not_scan() {
    let dir = tempdir().unwrap();
    let (c, counts) = counting_catalog(dir.path());
    c.create_database("db2", false).unwrap();
    c.create_table_typed(
        "db2.t",
        &cols(&["id", "name"]),
        &[None, None],
        &[false, false],
        &["INT".to_string(), "VARCHAR".to_string()],
        &[None, None],
    )
    .unwrap();
    c.create_index_typed("i1", "db2.t", "name", "FULLTEXT", &[])
        .unwrap();

    // Warm: the first lookup builds the table's entry.
    assert!(c.index_by_name("db2.t", "i1").unwrap().is_some());
    counts.reset();
    assert!(c.index_by_name("db2.t", "i1").unwrap().is_some());
    assert_eq!(c.indexes_of_table("db2.t").unwrap().len(), 1);
    assert_eq!(counts.get("scans"), 0, "a warm lookup read the store");

    // A miss still costs one bounded scan of that table, not a layout read.
    counts.reset();
    assert!(c.index_by_name("db2.t", "nope").unwrap().is_none());
    assert_eq!(counts.get("scans"), 0, "a warm miss should not scan either");

    // After a DDL the entry is rebuilt from that table's prefix only.
    c.create_index_typed("i2", "db2.t", "id", "SECONDARY", &[])
        .unwrap();
    counts.reset();
    assert!(c.index_by_name("db2.t", "i2").unwrap().is_some());
    // Bounded: the database record, the table record and its columns, the
    // table's own index prefix — never the whole `catalog|idx|` family.
    assert_eq!(counts.get("full_index_scans"), 0);
    assert!(
        counts.get("scans") <= 8,
        "a miss scanned {} prefixes",
        counts.get("scans")
    );
    counts.reset();
    assert!(c.index_by_name("db2.t", "i2").unwrap().is_some());
    assert_eq!(counts.get("scans"), 0);
}

#[test]
fn indexes_of_table_matches_list_indexes_and_follows_ddl() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Catalog::with_store(store);
    c.create_database("db2", false).unwrap();
    c.create_table_typed(
        "db2.t",
        &cols(&["id", "name"]),
        &[None, None],
        &[false, false],
        &["INT".to_string(), "VARCHAR".to_string()],
        &[None, None],
    )
    .unwrap();
    c.create_table_typed(
        "db2.other",
        &cols(&["id"]),
        &[None],
        &[false],
        &["INT".to_string()],
        &[None],
    )
    .unwrap();
    c.create_index_typed("i1", "db2.t", "name", "FULLTEXT", &[])
        .unwrap();
    c.create_index_typed("i2", "db2.t", "id", "SECONDARY", &[])
        .unwrap();
    c.create_index_typed("i1", "db2.other", "id", "SECONDARY", &[])
        .unwrap();

    let all = c.list_indexes().unwrap();
    let mut want: Vec<IndexMeta> = all.iter().filter(|i| i.table == "db2.t").cloned().collect();
    want.sort_by(|a, b| a.name.cmp(&b.name));
    let mut got = c.indexes_of_table("db2.t").unwrap();
    got.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(got, want);

    // A warm lookup still follows a DDL: the cache is dropped on entry.
    assert_eq!(
        c.index_by_name("db2.t", "i1").unwrap().unwrap().column,
        "name"
    );
    c.create_index_typed("i3", "db2.t", "id", "SECONDARY", &[])
        .unwrap();
    assert!(c.index_by_name("db2.t", "i3").unwrap().is_some());
    assert_eq!(c.indexes_of_table("db2.t").unwrap().len(), 3);
    assert!(c.index_by_name("db2.t", "nope").unwrap().is_none());
    assert!(c.indexes_of_table("db2.not_there").unwrap().is_empty());

    // A drop makes the lookup stop returning the index.
    assert!(c.drop_index_on("db2.t", "i2").unwrap());
    assert!(c.index_by_name("db2.t", "i2").unwrap().is_none());
    assert_eq!(c.indexes_of_table("db2.t").unwrap().len(), 2);
}

#[test]
fn create_and_lookup() {
    let dir = tempdir().unwrap();
    let c = Catalog::open(dir.path()).unwrap();
    let t1 = c.create_table("t1", &cols(&["a", "b", "c"])).unwrap();
    let t2 = c.create_table("t2", &cols(&["x"])).unwrap();
    assert_eq!(t1.id, 0);
    assert_eq!(t2.id, 1);
    // The C++ key space stores the **qualified** name, so compare by id:
    // the record a lookup returns names the table `default_db.t2`.
    assert_eq!(c.get_table(0).unwrap().map(|m| m.id), Some(t1.id));
    assert_eq!(
        c.get_table_by_name("t2").unwrap().map(|m| m.id),
        Some(t2.id)
    );
    assert_eq!(c.list_tables().unwrap().len(), 2);
}

#[test]
fn duplicate_name_is_rejected() {
    let dir = tempdir().unwrap();
    let c = Catalog::open(dir.path()).unwrap();
    c.create_table("x", &cols(&["a"])).unwrap();
    assert!(c.create_table("x", &cols(&["a"])).is_err());
}

#[test]
fn survives_reopen_with_columns() {
    let dir = tempdir().unwrap();
    {
        let c = Catalog::open(dir.path()).unwrap();
        c.create_table("persisted", &cols(&["id", "name"])).unwrap();
        c.flush().unwrap();
    }
    let c = Catalog::open(dir.path()).unwrap();
    let t = c.get_table_by_name("persisted").unwrap().unwrap();
    assert_eq!(t.columns, cols(&["id", "name"]));
    let t2 = c.create_table("another", &cols(&["z"])).unwrap();
    assert_eq!(t2.id, 1);
}

#[test]
fn sparse_store_hint_survives_reopen() {
    let dir = tempdir().unwrap();
    {
        let c = Catalog::open(dir.path()).unwrap();
        let t = c
            .create_table_typed_with_sparse_stores(
                "sp",
                &cols(&["id", "v"]),
                &[None, None],
                &[false, false],
                &["INTEGER".to_string(), "SPARSE(FLOAT,30000)".to_string()],
                &[None, None],
                &[None, Some(SparseStore::Sorted)],
            )
            .unwrap();
        // The in-memory value is what the caller declared; the hint lives
        // beside it.
        assert_eq!(t.types[1], "SPARSE(FLOAT,30000)");
        assert_eq!(t.sparse_stores[1], Some(SparseStore::Sorted));
        c.flush().unwrap();
    }
    let c = Catalog::open(dir.path()).unwrap();
    let t = c.get_table_by_name("sp").unwrap().unwrap();
    // The C++ encoding normalises the declaration (elem lower-cased, the
    // index width spelled out); reading it back gives that canonical form.
    assert_eq!(t.sparse_stores, vec![None, Some(SparseStore::Sorted)]);
    assert_eq!(t.types[1], "SPARSE(float,int16,30000)");
}

#[test]
fn multivector_storage_codec_survives_reopen() {
    let dir = tempdir().unwrap();
    {
        let c = Catalog::open(dir.path()).unwrap();
        c.create_table_typed(
            "mv",
            &cols(&["id", "v"]),
            &[None, None],
            &[false, false],
            &[
                "INTEGER".to_string(),
                "MULTIVECTOR(FLOAT,8) WITH (STORAGE=SCALAR_U8, MIN=-2, MAX=2)".to_string(),
            ],
            &[None, None],
        )
        .unwrap();
        c.flush().unwrap();
    }
    let c = Catalog::open(dir.path()).unwrap();
    let t = c.get_table_by_name("mv").unwrap().unwrap();
    assert_eq!(
        t.types[1],
        "MULTIVECTOR(float,8) WITH (STORAGE=SCALAR_U8, MIN=-2, MAX=2)"
    );
}

#[test]
fn sparse_store_suffix_in_type_text_is_split_out() {
    let dir = tempdir().unwrap();
    let c = Catalog::open(dir.path()).unwrap();
    let t = c
        .create_table_typed(
            "sp",
            &cols(&["v", "w"]),
            &[None, None],
            &[false, false],
            &[
                "SPARSE(FLOAT,100) WITH (SORTED)".to_string(),
                "SPARSE(FLOAT,100) WITH (sort)".to_string(),
            ],
            &[None, None],
        )
        .unwrap();
    assert_eq!(t.types, vec!["SPARSE(FLOAT,100)", "SPARSE(FLOAT,100)"]);
    assert_eq!(
        t.sparse_stores,
        vec![Some(SparseStore::Sorted), Some(SparseStore::Sort)]
    );
}

#[test]
fn cpp_only_catalog_keeps_the_sparse_hint() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    {
        let c = Catalog::with_store(store.clone());
        c.create_table_typed_with_sparse_stores(
            "default_db.sp",
            &cols(&["id", "v"]),
            &[None, None],
            &[false, false],
            &["INTEGER".to_string(), "SPARSE(FLOAT,30000)".to_string()],
            &[None, None],
            &[None, Some(SparseStore::Sorted)],
        )
        .unwrap();
    }
    // The hint is written to the C++ `sort` field and read back from it.
    let c = Catalog::with_store(store);
    let t = c.get_table_by_name("default_db.sp").unwrap().unwrap();
    assert_eq!(t.types[1], "SPARSE(float,int16,30000)");
    assert_eq!(t.sparse_stores[1], Some(SparseStore::Sorted));
}

#[test]
fn drop_table() {
    let dir = tempdir().unwrap();
    let c = Catalog::open(dir.path()).unwrap();
    c.create_table("d", &cols(&["a"])).unwrap();
    assert!(c.drop_table("d").unwrap());
    assert!(c.get_table_by_name("d").unwrap().is_none());
    assert!(!c.drop_table("d").unwrap());
}

/// Write counters for a [`CountingStore`], so a test can assert that a DDL
/// commits once and touches nothing outside its batch.
#[derive(Default)]
struct Counts {
    puts: std::sync::atomic::AtomicUsize,
    deletes: std::sync::atomic::AtomicUsize,
    batches: std::sync::atomic::AtomicUsize,
    batch_items: std::sync::atomic::AtomicUsize,
    scans: std::sync::atomic::AtomicUsize,
    /// Scans of the whole index family (`catalog|idx|` with no table): the
    /// O(all tables) read the per-table directory exists to avoid.
    full_index_scans: std::sync::atomic::AtomicUsize,
}

impl Counts {
    fn reset(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.puts.store(0, SeqCst);
        self.deletes.store(0, SeqCst);
        self.batches.store(0, SeqCst);
        self.batch_items.store(0, SeqCst);
        self.scans.store(0, SeqCst);
        self.full_index_scans.store(0, SeqCst);
    }
    fn get(&self, what: &str) -> usize {
        use std::sync::atomic::Ordering::SeqCst;
        match what {
            "puts" => self.puts.load(SeqCst),
            "deletes" => self.deletes.load(SeqCst),
            "batches" => self.batches.load(SeqCst),
            "items" => self.batch_items.load(SeqCst),
            "scans" => self.scans.load(SeqCst),
            "full_index_scans" => self.full_index_scans.load(SeqCst),
            other => panic!("unknown counter {other}"),
        }
    }
}

/// Passes every operation through and counts the write calls.
struct CountingStore {
    inner: Arc<dyn MetaStore>,
    counts: Arc<Counts>,
}

impl MetaStore for CountingStore {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.counts
            .puts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.put(key, value)
    }

    fn delete(&self, key: &[u8]) -> Result<()> {
        self.counts
            .deletes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.delete(key)
    }

    fn atomic_batch(&self, items: &[(Vec<u8>, Option<Vec<u8>>)]) -> Result<()> {
        self.counts
            .batches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.counts
            .batch_items
            .fetch_add(items.len(), std::sync::atomic::Ordering::SeqCst);
        self.inner.atomic_batch(items)
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.counts
            .scans
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if prefix == b"catalog|idx|" {
            self.counts
                .full_index_scans
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.scan_prefix(prefix)
    }

    fn count_prefix(&self, prefix: &[u8]) -> Result<usize> {
        self.inner.count_prefix(prefix)
    }

    fn flush(&self) -> Result<()> {
        self.inner.flush()
    }
}

fn counting_catalog(dir: &std::path::Path) -> (Catalog, Arc<Counts>) {
    let inner: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir).unwrap());
    let counts = Arc::new(Counts::default());
    let store: Arc<dyn MetaStore> = Arc::new(CountingStore {
        inner,
        counts: counts.clone(),
    });
    (Catalog::with_store(store), counts)
}

#[test]
fn index_chunk_and_coverage_publish_in_one_batch() {
    let dir = tempdir().unwrap();
    let (c, counts) = counting_catalog(dir.path());
    let set = layout::SegmentSet {
        db_id: "1".into(),
        table_id: "0".into(),
        segments: Vec::new(),
    };
    let segment = layout::IndexSegment {
        index_id: 1,
        segment_id: 0,
        chunks: Vec::new(),
    };
    let chunk = layout::IndexChunk {
        chunk_id: 0,
        base_name: String::new(),
        base_row_id: 0,
        row_count: 3,
        term_count: 4,
        index_size: 0,
        commit_ts: 7,
    };
    counts.reset();
    let written = c.append_index_chunk(&set, &segment, &chunk).unwrap();
    assert_eq!(counts.get("puts"), 0);
    assert_eq!(counts.get("batches"), 1);
    assert_eq!(counts.get("items"), written);
    let covered = layout::read_index_coverage(c.store().as_ref(), "1", "0", "1")
        .unwrap()
        .unwrap();
    assert_eq!(
        covered,
        layout::read_index_chunks(c.store().as_ref(), "1", "0", "1").unwrap()
    );
}

/// `DROP TABLE` is one commit: the name and the table record go together.
#[test]
fn drop_table_is_one_batch() {
    let dir = tempdir().unwrap();
    {
        let (c, counts) = counting_catalog(dir.path());
        c.create_table("d", &cols(&["a"])).unwrap();
        counts.reset();
        assert!(c.drop_table("d").unwrap());
        // One commit: the C++ layout is rewritten in a single batch, so a
        // crash cannot leave the name pointing at a half-removed table.
        assert_eq!(counts.get("batches"), 1);
    }
    // What a reopened catalog sees: the name is gone, not just the record.
    let c = Catalog::open(dir.path()).unwrap();
    assert!(c.get_table_by_name("d").unwrap().is_none());
    assert!(c.list_tables().unwrap().is_empty());
}

/// A catalog with no `next_table_id` tag must not reuse a **dropped**
/// table's id.
///
/// A `drop|tbl|…` marker keeps the table's records and its `tbl_N`
/// directory until `Cleanup`, while `tables()` hides it at once. Recovering
/// the counter from the live tables alone therefore handed the dropped id
/// to the next `CREATE TABLE`, which then inherited its blocks.
#[test]
fn a_dropped_table_id_is_not_handed_out_again_without_a_counter_tag() {
    let dir = tempdir().unwrap();
    {
        let c = Catalog::open(dir.path()).unwrap();
        let first = c.create_table("keep", &cols(&["a"])).unwrap();
        let second = c.create_table("gone", &cols(&["a"])).unwrap();
        assert_eq!((first.id, second.id), (0, 1));
        assert!(c.drop_table("gone").unwrap());
        assert_eq!(c.list_tables().unwrap().len(), 1, "the drop hides it");
        // The marker still holds id 1.
        assert!(!c.store.scan_prefix(b"drop|tbl|").unwrap().is_empty());
    }
    // Remove the tag the counter lives in, so the fallback is exercised.
    {
        let store = RocksMetaStore::open(dir.path()).unwrap();
        let tag = storage::catalog_format::catalog_db_tag_key("1", "next_table_id");
        store.delete(tag.as_bytes()).unwrap();
        store.flush().unwrap();
    }
    let c = Catalog::open(dir.path()).unwrap();
    let fresh = c.create_table("fresh", &cols(&["a"])).unwrap();
    assert!(
        fresh.id > 1,
        "id {} was reused while the dropped table still owns its directory",
        fresh.id
    );
}

/// `RENAME TABLE` is one commit: the table, the new name and the removal of
/// the old name land together.
#[test]
fn rename_table_is_one_batch() {
    let dir = tempdir().unwrap();
    let (c, counts) = counting_catalog(dir.path());
    let created = c.create_table("old", &cols(&["a"])).unwrap();
    counts.reset();
    c.rename_table("old", "new").unwrap();
    // One commit, for the same reason as `DROP TABLE`.
    assert_eq!(counts.get("batches"), 1);
    assert!(c.get_table_by_name("old").unwrap().is_none());
    let renamed = c.get_table_by_name("new").unwrap().unwrap();
    assert_eq!(renamed.id, created.id);
    // The C++ key space names the table qualified.
    assert_eq!(renamed.name, "default_db.new");
}

/// The native `idx:` keys are never read, so a legacy record cannot make an
/// index appear twice - the read paths derive the list from the C++ key
/// space alone (plan §4.1 / r10 #3).
#[test]
fn a_legacy_index_record_cannot_duplicate_an_index() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Catalog::with_store(store);
    c.create_table_typed(
        "default_db.t",
        &cols(&["doc"]),
        &[None],
        &[false],
        &["VARCHAR".to_string()],
        &[None],
    )
    .unwrap();
    c.create_index_typed("idx", "default_db.t", "doc", "FULLTEXT", &[])
        .unwrap();
    // A stray record of the pre-scoping shape, as an older store may hold.
    // The native record's own encoding: `table\tcolumn\ttype\topts\tid`.
    c.store()
        .put(b"idx:idx", b"default_db.t\tdoc\tFULLTEXT\t\t1")
        .unwrap();
    assert_eq!(
        c.indexes_of_table("default_db.t").unwrap().len(),
        1,
        "the C++ key space names the index once"
    );
    assert_eq!(c.list_indexes().unwrap().len(), 1);
    // Dropping removes the index from the C++ key space; the stray native
    // record is left where it is: nothing writes (or sweeps) that key
    // space, and the byte gate compares it verbatim.
    assert!(c.drop_index("default_db.t", "idx").unwrap().is_some());
    assert!(c.indexes_of_table("default_db.t").unwrap().is_empty());
    assert!(c.list_indexes().unwrap().is_empty());
}

/// A legacy `idx:{name}` record cannot make an index be listed twice: the
/// catalog derives every list from the C++ key space alone.
#[test]
fn a_legacy_index_record_does_not_duplicate_the_declaration() {
    let dir = tempdir().unwrap();
    let (c, counts) = counting_catalog(dir.path());
    c.create_table("default_db.t", &cols(&["doc"])).unwrap();
    c.store()
        .put(b"idx:idx", b"t\tdoc\tFULLTEXT\t\t1")
        .expect("seed the legacy record");
    counts.reset();
    c.create_index_typed("idx", "default_db.t", "doc", "FULLTEXT", &[])
        .unwrap();
    // The invariant is "one index, once": the C++ declaration is the only
    // one a reader sees. The legacy `idx:` record is left where it is - the
    // catalog never reads (or sweeps) that key space, which is what keeps
    // the store byte-identical to a C++ engine's.
    assert!(c.store().get(b"idx:idx").unwrap().is_some());
    assert_eq!(c.list_indexes().unwrap().len(), 1);
    assert_eq!(c.indexes_of_table("default_db.t").unwrap().len(), 1);
}

/// `DROP INDEX … ON t2` drops `t2`'s index only, in one commit: `t1`'s
/// index of the same name stays declared.
#[test]
fn drop_index_takes_only_the_named_tables_index() {
    let dir = tempdir().unwrap();
    let (c, counts) = counting_catalog(dir.path());
    c.create_table("default_db.t1", &cols(&["doc"])).unwrap();
    c.create_table("default_db.t2", &cols(&["doc"])).unwrap();
    c.create_index_typed("shared", "default_db.t1", "doc", "FULLTEXT", &[])
        .unwrap();
    let t2_id = c
        .create_index_typed("shared", "default_db.t2", "doc", "FULLTEXT", &[])
        .unwrap()
        .id;
    counts.reset();
    assert_eq!(
        c.drop_index("default_db.t2", "shared").unwrap(),
        Some(DroppedIndex {
            index_id: Some(t2_id),
        })
    );
    assert_eq!(counts.get("batches"), 1);
    let left: Vec<String> = c
        .list_indexes()
        .unwrap()
        .into_iter()
        .map(|im| im.table)
        .collect();
    assert_eq!(left, ["default_db.t1"]);
    assert_eq!(c.drop_index("default_db.t2", "shared").unwrap(), None);

    // Recreating the same name hands out a new id, and the next drop
    // reports that new id rather than the earlier one.
    let t2_recreated_id = c
        .create_index_typed("shared", "default_db.t2", "doc", "FULLTEXT", &[])
        .unwrap()
        .id;
    assert_ne!(t2_recreated_id, t2_id);
    assert_eq!(
        c.drop_index("default_db.t2", "shared").unwrap(),
        Some(DroppedIndex {
            index_id: Some(t2_recreated_id),
        })
    );

    // An index without a column (an expression target) lives in its
    // table's name-only tag; the drop edits that table's tag only and
    // reports `index_id: None`.
    c.create_index("expr", "default_db.t1", "").unwrap();
    c.create_index("expr", "default_db.t2", "").unwrap();
    assert_eq!(
        c.drop_index("default_db.t2", "expr").unwrap(),
        Some(DroppedIndex { index_id: None })
    );
    assert!(c.index_by_name("default_db.t1", "expr").unwrap().is_some());
    assert!(c.index_by_name("default_db.t2", "expr").unwrap().is_none());
}

/// A table id is per database, so `get_table` refuses an ambiguous one.
///
/// The first table of `default_db` and the first table of `db2` both get id
/// `0`; answering with "the first match" silently returns the wrong table to
/// a caller that created the other one.
#[test]
fn a_table_id_shared_by_two_databases_is_reported() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Catalog::with_store(store);
    let a = c.create_table("default_db.a", &cols(&["x"])).unwrap();
    c.create_database("db2", true).unwrap();
    let b = c.create_table("db2.b", &cols(&["x"])).unwrap();
    assert_eq!(a.id, b.id, "both are the first table of their database");

    let err = c.get_table(a.id).unwrap_err().to_string();
    assert!(err.contains("ambiguous"), "{err}");
    assert!(
        err.contains("default_db.a") && err.contains("db2.b"),
        "{err}"
    );

    // A qualified name still names exactly one table.
    assert_eq!(c.get_table_by_name("db2.b").unwrap().unwrap().id, b.id);
}

/// A **bare** table name resolves to `default_db`, not to a database of
/// that name.
///
/// `create_index("i", "t", …)` read the database part off the string, so it
/// looked for a database called `t` and failed on a cold catalog.
#[test]
fn a_bare_table_name_resolves_to_default_db() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Catalog::with_store(store);
    c.create_table("default_db.t", &cols(&["doc"])).unwrap();
    // No database named `t` exists; the bare form must still work.
    c.create_index_typed("i", "t", "doc", "FULLTEXT", &[])
        .unwrap();
    let index = c
        .index_by_name("default_db.t", "i")
        .unwrap()
        .expect("the index was declared on default_db.t");
    assert_eq!(index.table, "default_db.t");
    assert!(!c.has_database_record("t").unwrap());
}

/// A bare `ADD COLUMN` stages into the database its table actually lives in.
///
/// The lookup resolves a bare name through every database, but the staging
/// call recomputed the database from the argument and fell back to `1` when
/// no database had that name. The new column record and the
/// `next_column_id` tag then landed in database 1, so the table never saw
/// the column.
#[test]
fn a_bare_add_column_stages_into_the_tables_database() {
    let dir = tempdir().unwrap();
    let c = Catalog::open(dir.path()).unwrap();
    c.create_database("db2", false).unwrap();
    c.create_table("db2.t", &cols(&["a"])).unwrap();
    // No database named `t`: the bare lookup still finds `db2.t` because
    // `default_db` has no `t`.
    let added = c
        .add_columns_typed(
            "t",
            &["b".to_string()],
            &[None],
            &[false],
            &["INT".to_string()],
            &[None],
        )
        .unwrap();
    assert_eq!(added.name, "db2.t");
    assert_eq!(added.columns, cols(&["a", "b"]));
    // Reopening reads the same schema back - the record went to `db2`, not
    // to database 1 where the table cannot see it.
    c.flush().unwrap();
    // The store takes an OS lock, so the first handle has to go before the
    // second opens the same directory.
    drop(c);
    let reopened = Catalog::open(dir.path()).unwrap();
    let meta = reopened.get_table_by_name("db2.t").unwrap().unwrap();
    assert_eq!(meta.columns, cols(&["a", "b"]));
}

/// A bare `CREATE TABLE t` belongs to `default_db` even when a database
/// **named** `t` exists.
///
/// `t` was read as `<db>.<table>`, so the same statement created `t.t` on a
/// directory with a database `t` and `default_db.t` elsewhere. A reader
/// resolves the bare name in `default_db` first, so the table it found was
/// not the one `CREATE` reported - and `default_db.t` was still free to be
/// created, shadowing the first.
#[test]
fn a_bare_table_name_creates_in_default_db_even_when_a_database_shares_it() {
    let dir = tempdir().unwrap();
    let c = Catalog::open(dir.path()).unwrap();
    c.create_database("t", false).unwrap();
    // A table inside database `t` exists, so a bare lookup that falls
    // through to other databases would answer about it.
    c.create_table("t.t", &cols(&["other"])).unwrap();

    let created = c.create_table("t", &cols(&["doc"])).unwrap();
    assert_eq!(
        created.name, "default_db.t",
        "a bare name is not qualified by a database's name"
    );
    // The row really is under `default_db`: the qualified lookup finds it,
    // and it is distinct from the table inside database `t`.
    let by_name = c.get_table_by_name("default_db.t").unwrap().unwrap();
    assert_eq!(by_name.id, created.id);
    assert_eq!(by_name.columns, cols(&["doc"]));
    let inside_t = c.get_table_by_name("t.t").unwrap().unwrap();
    assert_ne!(inside_t.name, created.name, "the two are distinct tables");

    // Creating the same bare name again is a duplicate, not a new table.
    assert!(c.create_table("t", &cols(&["doc"])).is_err());
}

/// A **bare** table name drops the index it names, and only that one.
///
/// The index records store the table qualified, so a bare `t` compared
/// against `default_db.t` matched nothing: the call answered `false` and
/// the index stayed declared.
#[test]
fn drop_index_on_resolves_a_bare_table_name() {
    let dir = tempdir().unwrap();
    let c = Catalog::open(dir.path()).unwrap();
    c.create_database("db2", false).unwrap();
    c.create_table("default_db.t", &cols(&["doc"])).unwrap();
    c.create_table("db2.t", &cols(&["doc"])).unwrap();
    c.create_index_typed("i", "default_db.t", "doc", "FULLTEXT", &[])
        .unwrap();
    // The same index name on the other database's table.
    c.create_index_typed("i", "db2.t", "doc", "FULLTEXT", &[])
        .unwrap();

    assert!(c.drop_index_on("t", "i").unwrap(), "the bare name resolved");
    // The table that was named lost its index...
    assert!(c.index_by_name("default_db.t", "i").unwrap().is_none());
    // ...and the other database's same-named index is untouched.
    assert!(c.index_by_name("db2.t", "i").unwrap().is_some());
}

/// The table-qualified drop, used by `DROP TABLE` and `ALTER`, is a commit
/// too.
#[test]
fn drop_index_on_is_one_batch() {
    let dir = tempdir().unwrap();
    let (c, counts) = counting_catalog(dir.path());
    c.create_table("default_db.t", &cols(&["doc"])).unwrap();
    c.create_index_typed("i", "default_db.t", "doc", "FULLTEXT", &[])
        .unwrap();
    counts.reset();
    assert!(c.drop_index_on("default_db.t", "i").unwrap());
    assert!(c.list_indexes().unwrap().is_empty());
    // The `drop|idx|` marker and the layout rewrite that removes the
    // `catalog|idx|` records are **one** commit. Staging the marker on its
    // own committed it first, so a failure in the rewrite left the index
    // deprecated by the marker and still declared by the catalog.
    assert_eq!(counts.get("batches"), 1);
}

/// In C++-only mode every DDL republishes the whole layout; the prefix
/// sweep and the rewrite are one commit, so a crash cannot leave a
/// partially emptied layout for the C++ engine to read.
#[test]
fn cpp_only_ddl_is_one_batch() {
    let dir = tempdir().unwrap();
    let (c, counts) = counting_catalog(dir.path());
    c.create_database("db2", false).unwrap();
    c.create_table_typed(
        "db2.t",
        &cols(&["id", "name"]),
        &[None, None],
        &[false, false],
        &["INTEGER".into(), "VARCHAR".into()],
        &[None, None],
    )
    .unwrap();
    counts.reset();
    assert!(c.drop_table("db2.t").unwrap());
    assert_eq!(counts.get("batches"), 1);
    assert_eq!(counts.get("puts"), 0);
    assert_eq!(counts.get("deletes"), 0);
    assert!(c.get_table_by_name("db2.t").unwrap().is_none());
    assert!(c.list_databases().unwrap().iter().any(|i| i == "db2"));
}

/// The batched writer must produce byte-identical records to the direct
/// one — this is the layout the C++ engine reads.
#[test]
fn write_cpp_layout_batch_matches_the_direct_writer() {
    let src = tempdir().unwrap();
    let dst = tempdir().unwrap();
    let c = Catalog::open(src.path()).unwrap();
    c.create_database("db2", false).unwrap();
    c.create_table_typed(
        "db2.t",
        &cols(&["id", "name"]),
        &[None, None],
        &[false, false],
        &["INTEGER".into(), "VARCHAR".into()],
        &[None, None],
    )
    .unwrap();
    c.create_index_typed("i", "db2.t", "name", "FULLTEXT", &[])
        .unwrap();
    let dbs = c.list_databases().unwrap();
    let tables = c.list_tables().unwrap();
    let indexes = c.list_indexes().unwrap();
    // A segment layer as a checkpoint publishes it: one segment, two blocks.
    // `default_db` is the first database, so the reference id is 1.
    let db_id = dbs.iter().position(|d| d == "db2").unwrap() as u64 + 1;
    let table_id = tables.iter().find(|t| t.name == "db2.t").unwrap().id;
    let segments = vec![SegmentSet {
        db_id: db_id.to_string(),
        table_id: table_id.to_string(),
        segments: vec![SegmentRecord {
            segment_id: 0,
            create_ts: CPP_MIRROR_TS,
            first_delete_ts: UNCOMMIT_TS,
            blocks: vec![
                BlockRecord {
                    block_id: 0,
                    commit_ts: CPP_MIRROR_TS,
                },
                BlockRecord {
                    block_id: 1,
                    commit_ts: CPP_MIRROR_TS,
                },
            ],
        }],
    }];

    let batch: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = c
        .write_layout_batch(&dbs, &tables, &indexes, &segments)
        .unwrap()
        .into_iter()
        .map(|(k, v)| (k, v.expect("the layout writer only writes")))
        .collect();

    let direct: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dst.path()).unwrap());
    // The direct writer preserves the segment layer already in the store, so
    // publish it first and the two paths see the same input.
    for set in &segments {
        crate::layout::write_segments(direct.as_ref(), set).unwrap();
    }
    c.write_layout(direct.as_ref()).unwrap();
    let written: std::collections::BTreeMap<Vec<u8>, Vec<u8>> =
        direct.scan_prefix(b"").unwrap().into_iter().collect();

    assert!(!batch.is_empty());
    assert_eq!(batch, written);
}

/// The segment layer is what makes a written block mirror visible to the
/// reference: `GetTableSegments` / `GetTableSegmentBlocks` enumerate
/// `catalog|seg|…` and `catalog|blk|…` by prefix, so a table with no
/// records there opens with zero segments.
#[test]
fn segment_layer_round_trips_and_sets_the_table_tags() {
    let src = tempdir().unwrap();
    let c = Catalog::open(src.path()).unwrap();
    c.create_table_typed(
        "t",
        &cols(&["id"]),
        &[None],
        &[false],
        &["INTEGER".into()],
        &[None],
    )
    .unwrap();
    let t = c.list_tables().unwrap()[0].clone();
    let db_id = "0".to_string();
    let tbl_id = t.id.to_string();
    let set = SegmentSet {
        db_id: db_id.clone(),
        table_id: tbl_id.clone(),
        segments: vec![SegmentRecord {
            segment_id: 0,
            create_ts: CPP_MIRROR_TS,
            first_delete_ts: UNCOMMIT_TS,
            blocks: vec![
                BlockRecord {
                    block_id: 0,
                    commit_ts: CPP_MIRROR_TS,
                },
                BlockRecord {
                    block_id: 1,
                    commit_ts: CPP_MIRROR_TS,
                },
            ],
        }],
    };
    let store = c.store();
    c.publish_segments(&set).unwrap();

    let back = crate::layout::read_segments(store.as_ref()).unwrap();
    assert_eq!(back, vec![set]);
    // `next_segment_id` is written as "0" and never advanced — the reference
    // does the same at `TableMeta::InitSet` (`table_meta_impl.cpp:274`) and
    // derives the id to hand out from the segment map
    // (`MetaTableObject::GetNextSegmentID`, `meta_tree_impl.cpp:657`).
    // `unsealed_segment_id` *is* maintained: it names the segment the engine
    // would still append to.
    let tag = |name: &str| {
        store
            .get(storage::catalog_format::catalog_table_tag_key(&db_id, &tbl_id, name).as_bytes())
            .unwrap()
            .map(|v| String::from_utf8_lossy(&v).to_string())
    };
    assert_eq!(tag("next_segment_id").as_deref(), Some("0"));
    assert_eq!(tag("unsealed_segment_id").as_deref(), Some("0"));

    // Publishing again with fewer blocks must not leave the stale record.
    let shrunk = SegmentSet {
        db_id,
        table_id: tbl_id,
        segments: vec![SegmentRecord {
            segment_id: 0,
            create_ts: CPP_MIRROR_TS,
            first_delete_ts: UNCOMMIT_TS,
            blocks: vec![BlockRecord {
                block_id: 0,
                commit_ts: CPP_MIRROR_TS,
            }],
        }],
    };
    c.publish_segments(&shrunk).unwrap();
    let back = crate::layout::read_segments(store.as_ref()).unwrap();
    assert_eq!(back, vec![shrunk]);
}

// ---- `Catalog::schema_at` -------------------------------------------
//
// The window rules are `column_timeline`'s, so these also pin that
// function's semantics - it had no test before.

/// Commits one DDL the way a statement does: capture its batch, restamp the
/// records to `ts`, apply them.
///
/// `restamp` is what turns the sentinel a DDL writes into the
/// transaction's commit ts, so this is the only way to build a directory
/// whose column records carry several distinct timestamps.
fn ddl_at<F>(c: &Catalog, ts: u64, f: F)
where
    F: FnOnce(&Catalog) -> Result<()>,
{
    // The DDL has already run inside `capture`; only its batch is left.
    let ((), mut batch) = c.capture(|| f(c)).unwrap();
    Catalog::restamp(&mut batch, ts);
    c.stage(&batch).unwrap();
}

fn schema_at_setup() -> (tempfile::TempDir, Catalog) {
    let dir = tempdir().unwrap();
    let store: Arc<dyn MetaStore> = Arc::new(RocksMetaStore::open(dir.path()).unwrap());
    let c = Catalog::with_store(store);
    c.create_database("db", false).unwrap();
    (dir, c)
}

fn names_at(c: &Catalog, ts: u64) -> Vec<String> {
    c.schema_at("db.t", ts)
        .unwrap()
        .map(|m| m.columns)
        .unwrap_or_default()
}

#[test]
fn schema_at_sees_a_column_from_its_create_ts() {
    let (_dir, c) = schema_at_setup();
    ddl_at(&c, 10, |c| {
        c.create_table_typed(
            "db.t",
            &cols(&["c1"]),
            &[None],
            &[false],
            &["INT".to_string()],
            &[None],
        )
        .map(|_| ())
    });
    ddl_at(&c, 20, |c| {
        c.add_columns_typed(
            "db.t",
            &["c2".to_string()],
            &[Some("7".to_string())],
            &[false],
            &["INT".to_string()],
            &[None],
        )
        .map(|_| ())
    });

    // Before the table existed: no schema (not "an empty one").
    assert!(c.schema_at("db.t", 9).unwrap().is_none());
    assert_eq!(names_at(&c, 10), vec!["c1"]);
    assert_eq!(names_at(&c, 19), vec!["c1"]);
    assert_eq!(names_at(&c, 20), vec!["c1", "c2"]);
    assert_eq!(names_at(&c, 99), vec!["c1", "c2"]);
}

#[test]
fn a_dropped_column_is_gone_from_its_drop_ts_inclusive() {
    let (_dir, c) = schema_at_setup();
    ddl_at(&c, 10, |c| {
        c.create_table_typed(
            "db.t",
            &cols(&["c1", "c2", "c3"]),
            &[None, None, None],
            &[false, false, false],
            &["INT".to_string(), "INT".to_string(), "VARCHAR".to_string()],
            &[None, None, None],
        )
        .map(|_| ())
    });
    ddl_at(&c, 20, |c| c.drop_column("db.t", "c2", &[]).map(|_| ()));

    // Before the DROP: all three, with c2's metadata intact.
    let before = c.schema_at("db.t", 19).unwrap().unwrap();
    assert_eq!(before.columns, cols(&["c1", "c2", "c3"]));
    assert_eq!(before.types[1], "INTEGER");
    // At the drop ts: already gone (`<=`, not `<`). Getting this wrong
    // writes the dropped column's file on the first checkpoint after it.
    assert_eq!(names_at(&c, 20), vec!["c1", "c3"]);
    assert_eq!(names_at(&c, 99), vec!["c1", "c3"]);
}

/// The case the checkpoint-race document is about: a column dropped and
/// created again is a **new record with a new id**, and a bound on each
/// side of the DROP must resolve the right one.
#[test]
fn a_recreated_column_has_a_new_id_and_both_incarnations_resolve() {
    let (_dir, c) = schema_at_setup();
    ddl_at(&c, 10, |c| {
        c.create_table_typed(
            "db.t",
            &cols(&["c1", "c2"]),
            &[None, None],
            &[false, false],
            &["INT".to_string(), "INT".to_string()],
            &[None, None],
        )
        .map(|_| ())
    });
    ddl_at(&c, 20, |c| c.drop_column("db.t", "c2", &[]).map(|_| ()));
    ddl_at(&c, 30, |c| {
        c.add_columns_typed(
            "db.t",
            &["c2".to_string()],
            &[Some("0.0".to_string())],
            &[false],
            &["FLOAT".to_string()],
            &[None],
        )
        .map(|_| ())
    });

    let old = c.schema_at("db.t", 19).unwrap().unwrap();
    let at = old
        .columns
        .iter()
        .position(|c| c == "c2")
        .expect("c2 was live before the DROP");
    let old_id = old.ids[at];
    assert_eq!(old.types[at], "INTEGER");

    let new = c.schema_at("db.t", 30).unwrap().unwrap();
    let at = new
        .columns
        .iter()
        .position(|c| c == "c2")
        .expect("c2 was recreated");
    assert_ne!(new.ids[at], old_id, "ids are never recycled");
    assert_eq!(new.types[at], "FLOAT", "the new incarnation's type");
}

/// `ids` must ascend: `table_meta_of` relies on `read_columns` ordering by
/// id, and the block writer walks the columns in that order.
#[test]
fn schema_at_returns_ids_ascending() {
    let (_dir, c) = schema_at_setup();
    ddl_at(&c, 10, |c| {
        c.create_table_typed(
            "db.t",
            &cols(&["a", "b", "c"]),
            &[None, None, None],
            &[false, false, false],
            &["INT".to_string(), "INT".to_string(), "INT".to_string()],
            &[None, None, None],
        )
        .map(|_| ())
    });
    ddl_at(&c, 20, |c| c.drop_column("db.t", "b", &[]).map(|_| ()));
    ddl_at(&c, 30, |c| {
        c.add_columns_typed(
            "db.t",
            &["d".to_string()],
            &[None],
            &[false],
            &["INT".to_string()],
            &[None],
        )
        .map(|_| ())
    });

    let meta = c.schema_at("db.t", 30).unwrap().unwrap();
    assert_eq!(meta.columns, cols(&["a", "c", "d"]));
    assert!(meta.ids.windows(2).all(|w| w[0] < w[1]), "{:?}", meta.ids);
}

/// `schema_at` and `schema_ids_at` must agree on which columns are live:
/// they are two views of the same window.
#[test]
fn schema_at_agrees_with_schema_ids_at() {
    let (_dir, c) = schema_at_setup();
    ddl_at(&c, 10, |c| {
        c.create_table_typed(
            "db.t",
            &cols(&["a", "b"]),
            &[None, None],
            &[false, false],
            &["INT".to_string(), "INT".to_string()],
            &[None, None],
        )
        .map(|_| ())
    });
    ddl_at(&c, 20, |c| c.drop_column("db.t", "a", &[]).map(|_| ()));
    for ts in [10u64, 15, 20, 25, 99] {
        let from_meta = c
            .schema_at("db.t", ts)
            .unwrap()
            .map(|m| m.ids)
            .unwrap_or_default();
        let from_ids = c.schema_ids_at("db.t", ts).unwrap();
        assert_eq!(from_meta, from_ids, "ts={ts}");
    }
}
