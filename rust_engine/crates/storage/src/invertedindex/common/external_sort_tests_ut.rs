use super::*;

/// Deterministic `rand()` stand-in (the reference seeds from libc `rand`,
/// whose stream differs between platforms).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    /// `rand() % bound`.
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// `RandStr<T>`: a random-length record whose first `sizeof(T)` bytes are
/// `key` and whose remaining bytes are `'a' + rand() % 26`.
fn rand_str(rng: &mut Rng, key: u32) -> Vec<u8> {
    let base = 4usize;
    let mut len = usize::try_from(rng.below(100)).expect("small") + base;
    while len == base {
        len = usize::try_from(rng.below(100)).expect("small") + base;
    }
    let mut record = vec![0u8; len];
    record[..4].copy_from_slice(&key.to_le_bytes());
    for byte in &mut record[4..] {
        *byte = b'a' + u8::try_from(rng.below(26)).expect("small");
    }
    record
}

fn write_run_header(
    file: &mut File,
    header_pos: u64,
    size: u32,
    count: u32,
    next: u64,
) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(header_pos))?;
    file.write_all(&size.to_le_bytes())?;
    file.write_all(&count.to_le_bytes())?;
    file.write_all(&next.to_le_bytes())?;
    Ok(())
}

/// `ExternalSortTest::CheckMerger<u32, u8>`.
fn check_merger(size: u64, buffer_size: u32, rng: &mut Rng) {
    let path = std::env::temp_dir().join(format!(
        "infinity_extsort_{}_{}.tt",
        std::process::id(),
        size
    ));
    let path_str = path.to_str().expect("utf-8 temp path").to_string();
    let mut file = File::create(&path).expect("create");
    file.write_all(&size.to_le_bytes()).expect("count");

    let run_num = 100u64;
    assert_eq!(size % run_num, 0);
    let per_run = size / run_num;
    for run in 0..run_num {
        let header_pos = file.stream_position().expect("tell");
        file.seek(SeekFrom::Current(16)).expect("header");
        let mut bytes = 0u32;
        for j in 0..per_run {
            let key = u32::try_from(run * per_run + j).expect("key fits");
            let record = rand_str(rng, key);
            file.write_all(&(record.len() as u8).to_le_bytes())
                .expect("len");
            file.write_all(&record).expect("record");
            bytes += 1 + record.len() as u32;
        }
        let next = file.stream_position().expect("tell");
        write_run_header(&mut file, header_pos, bytes, per_run as u32, next).expect("header");
        file.seek(SeekFrom::End(0)).expect("end");
    }
    file.sync_all().expect("sync");
    drop(file);

    SortMerger::<u32, u8>::new(&path_str, run_num as u32, buffer_size, 2)
        .run()
        .expect("merge");

    let mut file = File::open(&path).expect("open");
    let mut count = [0u8; 8];
    file.read_exact(&mut count).expect("count");
    let count = u64::from_le_bytes(count);
    assert_eq!(count, size);
    for i in 0..count {
        let mut len = [0u8; 1];
        file.read_exact(&mut len).expect("len");
        let mut record = vec![0u8; usize::from(len[0])];
        file.read_exact(&mut record).expect("record");
        let key = u32::from_le_bytes(record[..4].try_into().expect("width"));
        assert_eq!(key, u32::try_from(i).expect("key fits"), "record {i}");
    }
    fs::remove_file(&path).expect("cleanup");
}

/// `ExternalSortTest::test1`.
#[test]
fn test1() {
    let mut rng = Rng::new(0x05EE_D501);
    check_merger(1_000, 100_000, &mut rng);
    check_merger(10_000, 1_000_000, &mut rng);
}

/// `ExternalSortTest::CheckTermTuple`.
#[test]
fn test2() {
    let size = 100u64;
    let run_num = 10u32;
    let per_run = size / u64::from(run_num);
    let path =
        std::env::temp_dir().join(format!("infinity_extsort_term_{}.tt", std::process::id()));
    let path_str = path.to_str().expect("utf-8 temp path").to_string();
    let mut file = File::create(&path).expect("create");
    file.write_all(&size.to_le_bytes()).expect("count");

    for run in 0..run_num {
        let header_pos = file.stream_position().expect("tell");
        file.seek(SeekFrom::Current(16)).expect("header");
        let mut bytes = 0u32;
        for j in 0..per_run {
            let term = (u64::from(run) * per_run + j).to_string();
            let mut record = term.clone().into_bytes();
            record.push(0);
            record.extend_from_slice(&34_567u32.to_le_bytes());
            record.extend_from_slice(&run.to_le_bytes());
            record.extend_from_slice(&10_086u16.to_le_bytes());
            file.write_all(&(record.len() as u32).to_le_bytes())
                .expect("len");
            file.write_all(&record).expect("record");
            bytes += 4 + record.len() as u32;
        }
        let next = file.stream_position().expect("tell");
        write_run_header(&mut file, header_pos, bytes, per_run as u32, next).expect("header");
        file.seek(SeekFrom::End(0)).expect("end");
    }
    file.sync_all().expect("sync");
    drop(file);

    SortMerger::<TermTuple, u32>::new(&path_str, run_num, 1_000_000, 2)
        .run()
        .expect("merge");

    let mut file = File::open(&path).expect("open");
    let mut count = [0u8; 8];
    file.read_exact(&mut count).expect("count");
    assert_eq!(u64::from_le_bytes(count), size);
    let mut terms: Vec<Vec<u8>> = Vec::new();
    for _ in 0..size {
        let mut len = [0u8; 4];
        file.read_exact(&mut len).expect("len");
        let mut record = vec![0u8; u32::from_le_bytes(len) as usize];
        file.read_exact(&mut record).expect("record");
        let tuple = TermTuple::parse(&record).expect("tuple");
        assert_eq!(tuple.doc_id, 34_567);
        assert_eq!(tuple.doc_payload, 10_086);
        terms.push(tuple.term);
    }
    assert!(terms.windows(2).all(|pair| pair[0] <= pair[1]));
    fs::remove_file(&path).expect("cleanup");
}
