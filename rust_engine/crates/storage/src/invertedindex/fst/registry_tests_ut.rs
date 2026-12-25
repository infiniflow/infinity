use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    k: i32,
}

impl HashKey for Key {
    fn hash_key(&self) -> u64 {
        self.k as u64
    }
}

fn key(k: i32) -> Key {
    Key { k }
}

/// C++: `RegistryTest.InsertAndFind` (`registry_ut.cpp`).
#[test]
fn insert_and_find() {
    let mut registry: FstRegistry<Key, usize> = FstRegistry::new(3);

    // Slot 1 starts empty.
    assert_eq!(registry.find(&key(1)), RegistryEntry::Vacant(1));
    registry.insert(1, key(1), 100);
    assert_eq!(registry.find(&key(1)), RegistryEntry::Found(100));

    assert_eq!(registry.find(&key(2)), RegistryEntry::Vacant(2));
    registry.insert(2, key(2), 200);
    assert_eq!(registry.find(&key(2)), RegistryEntry::Found(200));

    assert_eq!(registry.find(&key(3)), RegistryEntry::Vacant(3));
    registry.insert(3, key(3), 300);
    assert_eq!(registry.find(&key(3)), RegistryEntry::Found(300));

    // 8 & 7 == 0.
    assert_eq!(registry.find(&key(8)), RegistryEntry::Vacant(0));
    registry.insert(0, key(8), 800);
    assert_eq!(registry.find(&key(8)), RegistryEntry::Found(800));

    // 16 collides with 8 and overwrites it.
    assert_eq!(registry.find(&key(16)), RegistryEntry::Vacant(0));
    registry.insert(0, key(16), 1600);
    assert_eq!(registry.find(&key(16)), RegistryEntry::Found(1600));

    // The previous occupant of slot 0 is gone.
    assert_eq!(registry.find(&key(8)), RegistryEntry::Vacant(0));
}
