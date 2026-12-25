use super::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::thread;

const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    fn rand_str(&mut self) -> String {
        let len = self.next() % 100 + 50;
        (0..len)
            .map(|_| CHARS[self.next() as usize % CHARS.len()] as char)
            .collect()
    }
}

#[test]
fn skiplist_test1() {
    let list = SkipList::new(NumComparator);
    const N: u32 = 50_000;
    const R: u32 = 50_000;
    let mut rng = Rng::new(1);
    let mut keys: HashMap<u32, u32> = HashMap::new();

    let a = 512u32;
    let b = 111u32;
    list.insert(a, b);
    assert_eq!(list.search(&a), Some(b));

    for _ in 0..N {
        let key = rng.next() % R;
        let value = rng.next() % R;
        if let std::collections::hash_map::Entry::Vacant(entry) = keys.entry(key) {
            entry.insert(value);
            list.insert(key, value);
            assert_eq!(list.search(&key), Some(value));
        }
    }
    for (key, value) in &keys {
        assert_eq!(list.search(key), Some(*value));
    }
    for (key, value) in &keys {
        let iter = list.begin_at(key);
        assert!(iter.is_valid());
        assert_eq!(iter.value(), Some(*value));
    }
}

#[test]
fn skiplist_test2() {
    let list = SkipList::new(KeyComparator);
    const N: usize = 200;
    let mut rng = Rng::new(2);
    let mut keys: HashMap<String, String> = HashMap::new();

    for i in 0..N {
        let key = format!("{}{}", rng.rand_str(), i);
        if let std::collections::hash_map::Entry::Vacant(entry) = keys.entry(key.clone()) {
            entry.insert(key.clone());
            list.insert(key.clone(), key.clone());
            assert_eq!(list.search(&key), Some(key.clone()));
        }
    }
    for (key, value) in &keys {
        assert_eq!(list.search(key), Some(value.clone()));
    }
    for (key, value) in &keys {
        let iter = list.begin_at(key);
        assert!(iter.is_valid());
        assert_eq!(iter.value(), Some(value.clone()));
    }
}

#[test]
fn skiplist_test3() {
    const NUM_THREADS: usize = 4;
    const NUM_OPERATIONS: usize = 1000;
    let list = Arc::new(SkipList::new(KeyComparator));
    let mut handles = Vec::new();
    for thread_id in 0..NUM_THREADS {
        let list = Arc::clone(&list);
        handles.push(thread::spawn(move || {
            let mut rng = Rng::new(thread_id as u64 + 1);
            for _ in 0..NUM_OPERATIONS {
                let key = rng.rand_str();
                if thread_id == 0 {
                    list.insert(key.clone(), key.clone());
                    assert_eq!(list.search(&key), Some(key.clone()));
                } else if let Some(result) = list.search(&key) {
                    assert_eq!(result, key);
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
}
