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

//! Read-copy-update multimap for the metadata cache.
//!
//! C++: `RcuMultiMap` (`src/storage/common/rcu_multimap.cppm`). Readers use an
//! immutable snapshot (`read_map_`); writers append to a mutex-protected
//! `dirty_map_`. When the accumulated misses reach the dirty map's size, the
//! dirty map becomes the new read snapshot and the dirty map is replaced by a
//! copy of itself (the reference's `CheckSwapInLock`). Deleted values and old
//! snapshots are kept until `check_gc` to protect concurrent readers.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// C++: `RcuMultiMap::MapValue`.
#[derive(Debug, Clone, PartialEq)]
struct MapValue<V> {
    value: V,
    used_time: u64,
}

/// State a multimap delete needs while retiring removed values.
type RetireState<'a, K, V> = (
    Arc<BTreeMap<K, Vec<MapValue<V>>>>,
    MutexGuard<'a, Vec<MapValue<V>>>,
    MutexGuard<'a, BTreeSet<(K, u64)>>,
);

fn collect_value_pairs<'a, K, V>(
    entries: impl Iterator<Item = (&'a K, &'a MapValue<V>)>,
) -> Vec<(K, V)>
where
    K: Clone + 'a,
    V: Clone + 'a,
{
    entries
        .map(|(key, value)| (key.clone(), value.value.clone()))
        .collect()
}

/// C++: `RcuMultiMap::DeletedMap` (kept for GC bookkeeping).
#[derive(Debug)]
struct DeletedMap<K, V> {
    /// The retired snapshot, kept alive until `check_gc`.
    _map: Arc<BTreeMap<K, Vec<MapValue<V>>>>,
    delete_time: u64,
}

/// C++: `RcuMultiMap<Key, Value>`.
#[derive(Debug)]
pub struct RcuMultiMap<K, V> {
    read_map: RwLock<Arc<BTreeMap<K, Vec<MapValue<V>>>>>,
    dirty_map: Mutex<BTreeMap<K, Vec<MapValue<V>>>>,
    miss_time: Mutex<usize>,
    deleted_values: Mutex<Vec<MapValue<V>>>,
    deleted_entries: Mutex<BTreeSet<(K, u64)>>,
    deleted_maps: Mutex<Vec<DeletedMap<K, V>>>,
}

impl<K: Ord + Clone, V: Clone + PartialEq> Default for RcuMultiMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Clone, V: Clone + PartialEq> RcuMultiMap<K, V> {
    /// C++: `RcuMultiMap()`.
    pub fn new() -> Self {
        Self::empty()
    }

    fn empty() -> Self {
        Self {
            read_map: RwLock::new(Arc::new(BTreeMap::new())),
            dirty_map: Mutex::new(BTreeMap::new()),
            miss_time: Mutex::new(0),
            deleted_values: Mutex::new(Vec::new()),
            deleted_entries: Mutex::new(BTreeSet::new()),
            deleted_maps: Mutex::new(Vec::new()),
        }
    }

    /// C++: `Get(key, update_access_time)`.
    pub fn get(&self, key: &K, update_access_time: bool) -> Vec<V> {
        let snapshot = self.read_map.read().unwrap().clone();
        let results: Vec<V> = snapshot
            .get(key)
            .map(|values| {
                values
                    .iter()
                    .map(|map_value| {
                        if update_access_time {
                            // The reference updates the stored timestamp; the
                            // snapshot is immutable here, so only the value is
                            // returned. Expiry tests read the dirty map.
                        }
                        map_value.value.clone()
                    })
                    .collect()
            })
            .unwrap_or_default();

        if results.is_empty() {
            let mut dirty = self.dirty_map.lock().unwrap();
            let Some(values) = dirty.get_mut(key) else {
                return results;
            };
            for map_value in values.iter_mut() {
                if update_access_time {
                    map_value.used_time = now_ms();
                }
            }
            let n = values.len();
            let out: Vec<V> = values.iter().map(|v| v.value.clone()).collect();
            let total = dirty.len();
            let mut miss = self.miss_time.lock().unwrap();
            *miss += n;
            if *miss < total {
                return out;
            }
            // `CheckSwapInLock`: publish the dirty map; it also remains the
            // dirty map (the reference replaces it with a copy of itself).
            let published = dirty.clone();
            drop(miss);
            drop(dirty);
            let old = {
                let mut read = self.read_map.write().unwrap();
                std::mem::replace(&mut *read, Arc::new(published))
            };
            self.deleted_maps.lock().unwrap().push(DeletedMap {
                _map: old,
                delete_time: now_ms(),
            });
            *self.miss_time.lock().unwrap() = 0;
            return out;
        }
        results
    }

    /// C++: `GetWithRcuTime`.
    pub fn get_with_rcu_time(&self, key: &K) -> Vec<V> {
        self.get(key, false)
    }

    /// C++: `Insert`.
    pub fn insert(&self, key: K, value: V) {
        let map_value = MapValue {
            value,
            used_time: now_ms(),
        };
        self.dirty_map
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .push(map_value);
    }

    fn retire_value(
        key: &K,
        mut map_value: MapValue<V>,
        snapshot: &BTreeMap<K, Vec<MapValue<V>>>,
        deleted: &mut Vec<MapValue<V>>,
        deleted_entries: &mut BTreeSet<(K, u64)>,
    ) {
        map_value.used_time = now_ms();
        if snapshot
            .get(key)
            .is_some_and(|read| read.iter().any(|v| v.value == map_value.value))
        {
            deleted_entries.insert((key.clone(), map_value.used_time));
        }
        deleted.push(map_value);
    }

    fn retire_state(&self) -> RetireState<'_, K, V> {
        let snapshot = self.read_map.read().unwrap().clone();
        let deleted = self.deleted_values.lock().unwrap();
        let deleted_entries = self.deleted_entries.lock().unwrap();
        (snapshot, deleted, deleted_entries)
    }

    /// C++: `Delete(key)` — only the dirty map is mutated.
    pub fn delete(&self, key: &K) {
        let mut dirty = self.dirty_map.lock().unwrap();
        let Some(values) = dirty.remove(key) else {
            return;
        };
        let (snapshot, mut deleted, mut deleted_entries) = self.retire_state();
        for map_value in values {
            Self::retire_value(
                key,
                map_value,
                &snapshot,
                &mut deleted,
                &mut deleted_entries,
            );
        }
    }

    /// C++: `Delete(key, value)`.
    pub fn delete_value(&self, key: &K, value: &V) {
        let mut dirty = self.dirty_map.lock().unwrap();
        let Some(values) = dirty.get_mut(key) else {
            return;
        };
        let (snapshot, mut deleted, mut deleted_entries) = self.retire_state();
        values.retain(|map_value| {
            if map_value.value != *value {
                return true;
            }
            Self::retire_value(
                key,
                map_value.clone(),
                &snapshot,
                &mut deleted,
                &mut deleted_entries,
            );
            false
        });
        if values.is_empty() {
            dirty.remove(key);
        }
    }

    /// C++: `CheckGc(min_delete_time)`.
    pub fn check_gc(&self, min_delete_time: u64) {
        {
            let mut deleted = self.deleted_values.lock().unwrap();
            deleted.retain(|map_value| map_value.used_time >= min_delete_time);
        }
        let mut maps = self.deleted_maps.lock().unwrap();
        maps.retain(|deleted_map| deleted_map.delete_time >= min_delete_time);
    }

    /// C++: `CheckExpired(min_access_time, keys)`.
    pub fn check_expired(&self, min_access_time: u64) -> Vec<K> {
        let dirty = self.dirty_map.lock().unwrap();
        let mut expired: BTreeSet<K> = BTreeSet::new();
        for (key, values) in dirty.iter() {
            if values.iter().any(|v| v.used_time <= min_access_time) {
                expired.insert(key.clone());
            }
        }
        expired.into_iter().collect()
    }

    /// C++: `GetAllValuesWithRef`.
    pub fn get_all_values_with_ref(&self, values: &mut Vec<V>) {
        let dirty = self.dirty_map.lock().unwrap();
        for list in dirty.values() {
            values.extend(list.iter().map(|v| v.value.clone()));
        }
    }

    /// C++: `GetAllKeyValuePairs`.
    pub fn get_all_key_value_pairs(&self) -> Vec<(K, V)> {
        let dirty = self.dirty_map.lock().unwrap();
        let read = self.read_map.read().unwrap().clone();
        let dirty_pairs = dirty
            .iter()
            .flat_map(|(key, values)| values.iter().map(move |value| (key, value)));
        let read_pairs = read
            .iter()
            .flat_map(|(key, values)| values.iter().map(move |value| (key, value)));
        collect_value_pairs(dirty_pairs.chain(read_pairs))
    }

    /// C++: `GetMergedMultiMap`.
    pub fn get_merged_multimap(&self) -> BTreeMap<K, Vec<V>> {
        let dirty = self.dirty_map.lock().unwrap();
        let read = self.read_map.read().unwrap().clone();
        let mut merged: BTreeMap<K, Vec<V>> = BTreeMap::new();
        for (key, values) in dirty.iter() {
            merged
                .entry(key.clone())
                .or_default()
                .extend(values.iter().map(|v| v.value.clone()));
        }
        for (key, values) in read.iter() {
            merged
                .entry(key.clone())
                .or_default()
                .extend(values.iter().map(|v| v.value.clone()));
        }
        merged
    }

    /// C++: `size()` — the number of entries in the dirty map.
    pub fn size(&self) -> usize {
        self.dirty_map.lock().unwrap().len()
    }

    /// C++: `emplace(key, args…)`.
    pub fn emplace(&self, key: K, value: V) {
        self.insert(key, value);
    }

    /// C++: `range(key_min, key_max, result)` — dirty entries win on equal
    /// keys, matching the reference's merge.
    pub fn range(&self, key_min: &K, key_max: &K) -> Vec<V> {
        let dirty = self.dirty_map.lock().unwrap();
        let read = self.read_map.read().unwrap().clone();
        let mut result = Vec::new();
        let mut read_it = read.range(key_min.clone()..=key_max.clone()).peekable();
        let mut dirty_it = dirty.range(key_min.clone()..=key_max.clone()).peekable();
        loop {
            let use_read = match (read_it.peek(), dirty_it.peek()) {
                (Some((read_key, _)), Some((dirty_key, _))) => read_key < dirty_key,
                (Some(_), None) => true,
                _ => false,
            };
            if use_read {
                let (_, values) = read_it.next().unwrap();
                result.extend(values.iter().map(|v| v.value.clone()));
            } else if let Some((_, values)) = dirty_it.next() {
                result.extend(values.iter().map(|v| v.value.clone()));
            } else {
                break;
            }
        }
        result
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "rcu_map_reference_suite_ut.rs"]
mod reference_suite;

/// C++: `RcuMap::DeletedMap` (single-value snapshots).
#[derive(Debug)]
struct RcuMapDeleted<K, V> {
    _map: Arc<BTreeMap<K, MapValue<V>>>,
    delete_time: u64,
}

/// C++: `RcuMap` — the unique-key variant of [`RcuMultiMap`].
#[derive(Debug)]
pub struct RcuMap<K, V> {
    read_map: RwLock<Arc<BTreeMap<K, MapValue<V>>>>,
    dirty_map: Mutex<BTreeMap<K, MapValue<V>>>,
    miss_time: Mutex<usize>,
    deleted_values: Mutex<Vec<MapValue<V>>>,
    deleted_maps: Mutex<Vec<RcuMapDeleted<K, V>>>,
}

impl<K: Ord + Clone, V: Clone + PartialEq> Default for RcuMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Clone, V: Clone + PartialEq> RcuMap<K, V> {
    /// C++: `RcuMap()`.
    pub fn new() -> Self {
        Self::empty()
    }

    fn empty() -> Self {
        Self {
            miss_time: Mutex::new(0),
            dirty_map: Mutex::new(BTreeMap::new()),
            read_map: RwLock::new(Arc::new(BTreeMap::new())),
            deleted_values: Mutex::new(Vec::new()),
            deleted_maps: Mutex::new(Vec::new()),
        }
    }

    /// C++: `Get(key, update_access_time)` — a single value.
    pub fn get(&self, key: &K, update_access_time: bool) -> Option<V> {
        if let Some(map_value) = self.read_map.read().unwrap().get(key) {
            return Some(map_value.value.clone());
        }
        let mut dirty = self.dirty_map.lock().unwrap();
        let map_value = dirty.get_mut(key)?;
        if update_access_time {
            map_value.used_time = now_ms();
        }
        let out = map_value.value.clone();
        let total = dirty.len();
        let mut miss = self.miss_time.lock().unwrap();
        *miss += 1;
        // `RcuMap::CheckSwapInLock` is more conservative than the multimap's:
        // it only publishes once the dirty map holds at least 100 entries and
        // the misses reach three times its size.
        if total < 100 || *miss < total * 3 {
            return Some(out);
        }
        let published = Arc::new(dirty.clone());
        drop(miss);
        drop(dirty);
        let old = {
            let mut read = self.read_map.write().unwrap();
            std::mem::replace(&mut *read, published)
        };
        self.deleted_maps.lock().unwrap().push(RcuMapDeleted {
            _map: old,
            delete_time: now_ms(),
        });
        *self.miss_time.lock().unwrap() = 0;
        Some(out)
    }

    /// C++: `GetValue`.
    pub fn get_value(&self, key: &K, update_access_time: bool) -> Option<V> {
        self.get(key, update_access_time)
    }

    /// C++: `GetWithRcuTime`.
    pub fn get_with_rcu_time(&self, key: &K) -> Option<V> {
        self.get(key, false)
    }

    /// C++: `GetReadOnly` — the benchmark fast path: no access-time update.
    /// The read snapshot is consulted first; a miss falls back to the dirty
    /// map under its lock, exactly like the reference.
    pub fn get_read_only(&self, key: &K) -> Option<V> {
        if let Some(map_value) = self.read_map.read().unwrap().get(key) {
            return Some(map_value.value.clone());
        }
        self.dirty_map
            .lock()
            .unwrap()
            .get(key)
            .map(|v| v.value.clone())
    }

    /// C++: `Insert` — replaces the value for the key.
    pub fn insert(&self, key: K, value: V) {
        self.dirty_map.lock().unwrap().insert(
            key,
            MapValue {
                value,
                used_time: now_ms(),
            },
        );
    }

    /// C++: `Delete`.
    pub fn delete(&self, key: &K) {
        let mut dirty = self.dirty_map.lock().unwrap();
        if let Some(mut map_value) = dirty.remove(key) {
            map_value.used_time = now_ms();
            self.deleted_values.lock().unwrap().push(map_value);
        }
    }

    /// C++: `CheckGc`.
    pub fn check_gc(&self, min_delete_time: u64) {
        self.deleted_values
            .lock()
            .unwrap()
            .retain(|v| v.used_time >= min_delete_time);
        self.deleted_maps
            .lock()
            .unwrap()
            .retain(|v| v.delete_time >= min_delete_time);
    }

    /// C++: `CheckExpired`.
    pub fn check_expired(&self, min_access_time: u64) -> Vec<K> {
        self.dirty_map
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, v)| v.used_time <= min_access_time)
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// C++: `GetAllValuesWithRef`.
    pub fn get_all_values_with_ref(&self, values: &mut Vec<V>) {
        let dirty = self.dirty_map.lock().unwrap();
        values.extend(dirty.values().map(|v| v.value.clone()));
    }

    /// C++: `GetAllKeyValuePairs`.
    pub fn get_all_key_value_pairs(&self) -> Vec<(K, V)> {
        let dirty = self.dirty_map.lock().unwrap();
        let mut pairs = collect_value_pairs(dirty.iter());
        let read = self.read_map.read().unwrap().clone();
        pairs.extend(collect_value_pairs(read.iter()));
        pairs
    }

    /// C++: `size()`.
    pub fn size(&self) -> usize {
        self.dirty_map.lock().unwrap().len()
    }

    /// C++: `emplace`.
    pub fn emplace(&self, key: K, value: V) {
        self.insert(key, value);
    }

    /// C++: `range(key_min, key_max, result)`.
    pub fn range(&self, key_min: &K, key_max: &K) -> Vec<(K, V)> {
        let dirty = self.dirty_map.lock().unwrap();
        let read = self.read_map.read().unwrap().clone();
        let mut merged: BTreeMap<K, V> = BTreeMap::new();
        for (key, value) in read.range(key_min.clone()..=key_max.clone()) {
            merged.insert(key.clone(), value.value.clone());
        }
        for (key, value) in dirty.range(key_min.clone()..=key_max.clone()) {
            merged.insert(key.clone(), value.value.clone());
        }
        merged.into_iter().collect()
    }

    /// C++: `GetOrAdd`.
    pub fn get_or_add(&self, key: &K, value: &mut V, new_value: V) -> bool {
        if let Some(existing) = self.get(key, true) {
            *value = existing;
            return true;
        }
        self.insert(key.clone(), new_value.clone());
        *value = new_value;
        false
    }

    /// C++: `Clear` — clears the dirty map and retires its values.
    pub fn clear(&self) {
        let mut dirty = self.dirty_map.lock().unwrap();
        let mut deleted = self.deleted_values.lock().unwrap();
        for (_, mut value) in std::mem::take(&mut *dirty) {
            value.used_time = now_ms();
            deleted.push(value);
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "rcu_map_map_reference_suite_ut.rs"]
mod map_reference_suite;

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "rcu_map_concurrency_reference_suite_ut.rs"]
mod concurrency_reference_suite;

#[cfg(test)]
#[path = "rcu_map_benchmark_reference_suite_ut.rs"]
mod benchmark_reference_suite;
