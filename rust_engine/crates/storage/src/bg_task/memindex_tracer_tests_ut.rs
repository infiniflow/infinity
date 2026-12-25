use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// C++ `TestCatalog`.
#[derive(Default)]
struct TestCatalog {
    memindexes: Mutex<HashMap<String, DummyIndexInMem>>,
    next_id: AtomicU64,
}

impl TestCatalog {
    fn new() -> Self {
        Self::default()
    }

    fn get_mem_indexes(&self) -> Vec<MemIndexDetail> {
        let memindexes = self.memindexes.lock().unwrap();
        let mut details: Vec<MemIndexDetail> =
            memindexes.values().map(DummyIndexInMem::detail).collect();
        details.sort_by_key(|detail| std::cmp::Reverse(detail.mem_used));
        details
    }

    fn get_mem_index(&self, index_name: &str) -> Option<DummyIndexInMem> {
        self.memindexes.lock().unwrap().get(index_name).cloned()
    }

    /// C++ `AppendMemIndex`: find-or-create, accumulate, then account the
    /// memory. The catalog lock is released before calling the tracer.
    fn append_mem_index(
        &self,
        index_name: &str,
        row_cnt: usize,
        mem_used: usize,
        tracer: &dyn MemIndexTracer,
    ) {
        {
            let mut memindexes = self.memindexes.lock().unwrap();
            let dummy = memindexes.entry(index_name.to_string()).or_insert_with(|| {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                DummyIndexInMem::new(id, "db1", "tbl1", index_name, 0)
            });
            dummy.row_cnt += row_cnt;
            dummy.mem_used += mem_used;
        }
        tracer.increase_memory_usage(mem_used);
    }

    fn dump_mem_index(&self, index_name: &str) {
        let memindex = self.memindexes.lock().unwrap().remove(index_name);
        if let Some(memindex) = memindex {
            memindex.dump();
        }
    }
}

/// C++ `TestMemIndexTracer`.
struct TestTracer {
    limit: usize,
    state: Arc<Mutex<TracerState>>,
    catalog: Arc<TestCatalog>,
    tx: Mutex<Option<Sender<Option<DumpMemIndexTask>>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl TestTracer {
    fn new(limit: usize, catalog: Arc<TestCatalog>) -> Arc<Self> {
        let (tx, rx): (
            Sender<Option<DumpMemIndexTask>>,
            Receiver<Option<DumpMemIndexTask>>,
        ) = channel();
        let state = Arc::new(Mutex::new(TracerState::default()));
        let thread_state = state.clone();
        let thread_catalog = catalog.clone();
        let join = thread::spawn(move || {
            while let Ok(Some(task)) = rx.recv() {
                let index = thread_catalog.get_mem_index(&task.index_name);
                thread_catalog.dump_mem_index(&task.index_name);
                if let Some(index) = index {
                    decrease_mem_used(&thread_state, index.mem_used);
                }
                dump_done(&thread_state, task.mem_index_id);
            }
        });
        Arc::new(Self {
            limit,
            state,
            catalog,
            tx: Mutex::new(Some(tx)),
            join: Mutex::new(Some(join)),
        })
    }
}

impl Drop for TestTracer {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.lock().unwrap().take() {
            let _ = tx.send(None);
        }
        if let Some(join) = self.join.lock().unwrap().take() {
            let _ = join.join();
        }
    }
}

impl MemIndexTracer for TestTracer {
    fn index_memory_limit(&self) -> usize {
        self.limit
    }

    fn state(&self) -> &Mutex<TracerState> {
        &self.state
    }

    fn all_mem_indexes(&self) -> Vec<MemIndexDetail> {
        self.catalog.get_mem_indexes()
    }

    fn trigger_dump(&self, task: DumpMemIndexTask) {
        if let Some(tx) = self.tx.lock().unwrap().as_ref() {
            let _ = tx.send(Some(task));
        }
    }
}

#[test]
fn test1() {
    let memory_limit = 50;
    let catalog = Arc::new(TestCatalog::new());
    let tracer = TestTracer::new(memory_limit, catalog.clone());

    catalog.append_mem_index("idx1", 10, 10, tracer.as_ref());
    catalog.append_mem_index("idx2", 30, 30, tracer.as_ref());
    catalog.append_mem_index("idx3", 20, 20, tracer.as_ref());

    thread::sleep(Duration::from_secs(1));
    // Check idx2 has been dumped.
    let details = catalog.get_mem_indexes();
    assert_eq!(details.len(), 2);
    for detail in &details {
        assert_ne!(detail.index_name, "idx2");
    }
}

#[test]
fn test2() {
    let memory_limit = 50;
    let catalog = Arc::new(TestCatalog::new());
    let tracer = TestTracer::new(memory_limit, catalog.clone());

    let thread_n = 2;
    let index_n = 10u64;
    let max_append_mem = 10u64;
    let iterate_n = 1000;
    let mut threads = Vec::new();
    for id in 0..thread_n {
        let catalog = catalog.clone();
        let tracer = tracer.clone();
        threads.push(thread::spawn(move || {
            let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ id as u64;
            for _ in 0..iterate_n {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let idx_i = (seed >> 33) % index_n;
                let mem = (seed >> 20) % max_append_mem + 1;
                let idx_name = format!("idx{idx_i}");
                catalog.append_mem_index(&idx_name, mem as usize, mem as usize, tracer.as_ref());
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}
