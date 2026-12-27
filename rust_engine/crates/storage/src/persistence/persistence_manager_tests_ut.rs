use super::*;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use tempfile::tempdir;

const OBJ_SIZE_LIMIT: usize = 128;

struct Fixture {
    _tmp: tempfile::TempDir,
    workspace: PathBuf,
    file_dir: PathBuf,
    pm: PersistenceManager,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempdir().unwrap();
        let workspace = tmp.path().join("persistence");
        let file_dir = tmp.path().join("persistence_src");
        fs::create_dir_all(&file_dir).unwrap();
        let pm = PersistenceManager::new(&workspace, &file_dir, OBJ_SIZE_LIMIT).unwrap();
        Self {
            _tmp: tmp,
            workspace,
            file_dir,
            pm,
        }
    }

    fn write_file(&self, name: &str, data: &str) -> String {
        let path = self.file_dir.join(name);
        fs::write(&path, data).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// C++ `PersistenceManagerTest::CheckObjData`.
    fn check_obj_data(&self, local_file_path: &Path, data: &str) {
        let result = self.pm.get_obj_cache(local_file_path);
        let obj_addr = self.pm.resolve_read(result);
        let obj_path = self.pm.get_obj_path(&obj_addr.obj_key);
        assert!(obj_path.exists());
        assert_eq!(obj_addr.part_size, data.len());

        let obj_file_size = fs::metadata(&obj_path).unwrap().len() as usize;
        assert!(
            obj_file_size <= OBJ_SIZE_LIMIT,
            "object {obj_file_size} exceeds {OBJ_SIZE_LIMIT}"
        );

        let mut file = fs::File::open(&obj_path).unwrap();
        file.seek(SeekFrom::Start(obj_addr.part_offset as u64))
            .unwrap();
        let mut buffer = vec![0u8; obj_addr.part_size];
        file.read_exact(&mut buffer).unwrap();
        assert_eq!(String::from_utf8(buffer).unwrap(), data);

        let res = self.pm.put_obj_cache(local_file_path).unwrap();
        self.pm.apply_write_result(&res).unwrap();
    }
}

#[test]
fn persist_file_basic() {
    let fixture = Fixture::new();
    let persist_str = "Persistence Manager Test";
    let file_path = fixture.write_file("persist_file", persist_str);

    let result = fixture
        .pm
        .persist(Path::new(&file_path), Path::new(&file_path))
        .expect("persist");
    fixture.pm.apply_write_result(&result).unwrap();
    let obj_addr = &result.obj_addr;
    assert!(obj_addr.valid());
    assert_eq!(obj_addr.part_size, persist_str.len());

    let result2 = fixture.pm.current_obj_finalize();
    fixture.pm.apply_write_result(&result2).unwrap();

    fixture.check_obj_data(Path::new(&file_path), persist_str);
}

#[test]
fn persist_multi_file() {
    let fixture = Fixture::new();
    let mut file_paths = Vec::new();
    let mut persist_strs = Vec::new();
    let mut obj_addrs = Vec::new();

    for i in 0..10 {
        let persist_str = format!("Persistence Manager Test {i}");
        let file_path = fixture.write_file(&format!("persist_file{i}"), &persist_str);
        file_paths.push(file_path.clone());
        persist_strs.push(persist_str);

        let result = fixture
            .pm
            .persist(Path::new(&file_path), Path::new(&file_path))
            .expect("persist");
        fixture.pm.apply_write_result(&result).unwrap();
        assert!(result.obj_addr.valid());
        assert_eq!(result.obj_addr.part_size, persist_strs[i].len());
        obj_addrs.push(result.obj_addr);
    }
    assert_eq!(file_paths.len(), persist_strs.len());
    assert_eq!(file_paths.len(), obj_addrs.len());

    let result = fixture.pm.current_obj_finalize();
    fixture.pm.apply_write_result(&result).unwrap();

    for (path, data) in file_paths.iter().zip(persist_strs.iter()) {
        fixture.check_obj_data(Path::new(path), data);
    }
}

#[test]
fn persist_file_multi_thread() {
    let fixture = Fixture::new();
    let mut file_paths = Vec::new();
    let mut persist_strs = Vec::new();
    let obj_addrs = Mutex::new(HashMap::new());

    for i in 0..10 {
        let persist_str = format!("Persistence Manager Test {i}");
        let file_path = fixture.write_file(&format!("persist_file{i}"), &persist_str);
        file_paths.push(file_path);
        persist_strs.push(persist_str);
    }

    std::thread::scope(|scope| {
        for (file_path, persist_str) in file_paths.iter().zip(persist_strs.iter()) {
            let obj_addrs = &obj_addrs;
            let pm = &fixture.pm;
            scope.spawn(move || {
                let result = pm
                    .persist(Path::new(file_path), Path::new(file_path))
                    .expect("persist");
                pm.apply_write_result(&result).unwrap();
                assert!(result.obj_addr.valid());
                assert_eq!(result.obj_addr.part_size, persist_str.len());
                obj_addrs
                    .lock()
                    .unwrap()
                    .insert(file_path.clone(), result.obj_addr);
            });
        }
    });

    assert_eq!(file_paths.len(), persist_strs.len());
    assert_eq!(file_paths.len(), obj_addrs.lock().unwrap().len());

    let result = fixture.pm.current_obj_finalize();
    fixture.pm.apply_write_result(&result).unwrap();

    for (path, data) in file_paths.iter().zip(persist_strs.iter()) {
        fixture.check_obj_data(Path::new(path), data);
    }
}

#[test]
fn cleanup_basic() {
    let fixture = Fixture::new();
    let mut file_paths = Vec::new();
    let mut persist_strs = Vec::new();
    let mut obj_addrs = Vec::new();
    let mut obj_paths = HashSet::new();

    for i in 0..10 {
        let persist_str = format!("Persistence Manager Test {i}");
        let file_path = fixture.write_file(&format!("persist_file{i}"), &persist_str);
        let result = fixture
            .pm
            .persist(Path::new(&file_path), Path::new(&file_path))
            .expect("persist");
        fixture.pm.apply_write_result(&result).unwrap();
        assert!(result.obj_addr.valid());
        assert_eq!(result.obj_addr.part_size, persist_str.len());
        file_paths.push(file_path);
        persist_strs.push(persist_str);
        obj_paths.insert(
            fixture
                .workspace
                .join(&result.obj_addr.obj_key)
                .to_string_lossy()
                .into_owned(),
        );
        obj_addrs.push(result.obj_addr);
    }
    assert_eq!(file_paths.len(), persist_strs.len());
    assert_eq!(file_paths.len(), obj_addrs.len());

    let result = fixture.pm.current_obj_finalize();
    fixture.pm.apply_write_result(&result).unwrap();

    for (path, data) in file_paths.iter().zip(persist_strs.iter()) {
        fixture.check_obj_data(Path::new(path), data);
    }
    for obj_path in &obj_paths {
        assert!(Path::new(obj_path).exists());
    }

    // The reference shuffles the paths; any order is valid because cleanup
    // only depends on the recorded ranges.
    file_paths.rotate_left(3);
    for file_path in &file_paths {
        let result = fixture.pm.cleanup(Path::new(file_path)).expect("cleanup");
        fixture.pm.apply_write_result(&result).unwrap();
    }
    for obj_path in &obj_paths {
        assert!(!Path::new(obj_path).exists(), "{obj_path} still exists");
    }
}
// -----------------------------------------------------------------------
// The records and the compose rules, against the values the reference
// wrote (measured on a 100-row table with `storage_type = "local"`).
// -----------------------------------------------------------------------

#[test]
fn obj_addr_json_matches_the_reference() {
    let addr = ObjAddr {
        obj_key: "01a167be-0114-7d50-b77c-82b3a6d8948e".to_string(),
        part_offset: 65560,
        part_size: 33816,
    };
    let text = addr.serialize();
    assert_eq!(
            text,
            "{\"obj_key\":\"01a167be-0114-7d50-b77c-82b3a6d8948e\",\"part_offset\":65560,\"part_size\":33816}"
        );
    assert_eq!(ObjAddr::deserialize(&text), Some(addr));
}

#[test]
fn obj_stat_json_matches_the_reference() {
    let stat = ObjStat::new(231496, 3, 0);
    assert_eq!(
        stat.to_json(),
        "{\"deleted_ranges\":[],\"obj_size\":231496,\"parts\":3}"
    );
    let parsed = ObjStat::from_json(&stat.to_json()).unwrap();
    assert_eq!((parsed.obj_size, parsed.parts), (231496, 3));
    assert!(parsed.deleted_ranges.is_empty());
}

#[test]
fn empty_file_maps_to_key_empty() {
    let fixture = Fixture::new();
    let path = fixture.write_file("empty", "");
    let result = fixture
        .pm
        .persist(Path::new(&path), Path::new(&path))
        .expect("persist");
    assert_eq!(result.obj_addr.obj_key, KEY_EMPTY);
    assert_eq!(result.obj_addr.part_size, 0);
    assert_eq!(result.persist_keys, vec![KEY_EMPTY.to_string()]);
}

#[test]
fn a_file_at_the_limit_gets_a_dedicated_object() {
    let fixture = Fixture::new();
    let data = "x".repeat(OBJ_SIZE_LIMIT);
    let path = fixture.write_file("big", &data);
    let result = fixture
        .pm
        .persist(Path::new(&path), Path::new(&path))
        .expect("persist");
    assert_ne!(result.obj_addr.obj_key, KEY_EMPTY);
    assert_eq!(result.obj_addr.part_offset, 0);
    assert_eq!(result.obj_addr.part_size, OBJ_SIZE_LIMIT);
    // The object holds exactly that file (no alignment padding, no footer).
    let object = fixture.pm.get_obj_path(&result.obj_addr.obj_key);
    assert_eq!(
        fs::metadata(&object).unwrap().len() as usize,
        OBJ_SIZE_LIMIT
    );
}

#[test]
fn a_composed_object_ends_with_the_footer() {
    let fixture = Fixture::new();
    let first = fixture.write_file("a", "first part");
    let second = fixture.write_file("b", "second");
    fixture
        .pm
        .persist(Path::new(&first), Path::new(&first))
        .unwrap();
    let result = fixture
        .pm
        .persist(Path::new(&second), Path::new(&second))
        .unwrap();
    let object = fixture.pm.get_obj_path(&result.obj_addr.obj_key);
    let sealed = fixture.pm.current_obj_finalize();
    fixture.pm.apply_write_result(&sealed).unwrap();
    let bytes = fs::read(&object).unwrap();
    // Two parts -> a `u32 = 1` footer after the aligned payload.
    assert_eq!(&bytes[bytes.len() - 4..], &1u32.to_le_bytes());
    // The footer starts at `current_object_size_`, the end of the last
    // part, not at the next aligned offset (`CurrentObjFinalizeNoLock`).
    assert_eq!(
        bytes.len(),
        (result.obj_addr.part_offset + result.obj_addr.part_size) + 4
    );
}

#[test]
fn a_full_object_is_sealed_and_a_second_one_starts() {
    let fixture = Fixture::new();
    let chunk = "y".repeat(70);
    let first = fixture.write_file("c1", &chunk);
    let second = fixture.write_file("c2", &chunk);
    let a = fixture
        .pm
        .persist(Path::new(&first), Path::new(&first))
        .unwrap()
        .obj_addr;
    // 70 + 70 > 128: the second file does not fit in the current object.
    let b = fixture
        .pm
        .persist(Path::new(&second), Path::new(&second))
        .unwrap()
        .obj_addr;
    assert_ne!(a.obj_key, b.obj_key);
    assert_eq!(b.part_offset, 0);
    let stat = fixture.pm.inner.lock().unwrap();
    assert_eq!(stat.objects.get(&a.obj_key).map(|s| s.parts), Some(1));
}

#[tokio::test]
async fn catalog_records_round_trip() {
    let tmp = tempdir().unwrap();
    let workspace = tmp.path().join("persistence");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(data_dir.join("db_1/tbl_0/seg_0/blk_0")).unwrap();
    let catalog = tmp.path().join("catalog");
    fs::create_dir_all(&catalog).unwrap();
    let store = Arc::new(crate::RocksMetaStore::open(&catalog).unwrap());

    let file = data_dir.join("db_1/tbl_0/seg_0/blk_0/version");
    fs::write(&file, b"payload").unwrap();
    // `persist` consumes the spool file, as the reference does.
    let spool = tmp.path().join("spool");
    fs::write(&spool, b"payload").unwrap();

    {
        let pm = PersistenceManager::with_catalog(
            store.clone() as Arc<dyn MetaStore>,
            &workspace,
            &data_dir,
            OBJ_SIZE_LIMIT,
        )
        .unwrap();
        let result = pm.persist(&file, &spool).unwrap();
        assert!(!result.obj_addr.obj_key.is_empty());
    }

    // A second manager sees the record and can rebuild the data file.
    let pm = PersistenceManager::with_catalog(
        store.clone() as Arc<dyn MetaStore>,
        &workspace,
        &data_dir,
        OBJ_SIZE_LIMIT,
    )
    .unwrap();
    assert_eq!(pm.get_file_size(&file).unwrap(), 7);
    fs::remove_file(&file).unwrap();
    assert_eq!(pm.restore_missing_files().await.unwrap(), 1);
    assert_eq!(fs::read(&file).unwrap(), b"payload");
}
