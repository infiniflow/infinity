use super::*;

/// `src/unit_test/storage/column_vector/selection_ut.cpp::SelectionTest/test1`.
#[test]
fn selection_matches_the_reference() {
    let mut s = Selection::new();
    // Uninitialized: Append/Size/Capacity are errors, Get is the identity.
    assert!(s.append(1).is_err());
    assert!(s.size().is_err());
    assert!(s.capacity().is_err());
    assert!(s.initialize(u16::MAX as usize + 1).is_err());
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(s.get(i).unwrap(), i);
    }

    s.initialize_default().unwrap();
    assert_eq!(s.size().unwrap(), 0);
    assert_eq!(s.capacity().unwrap(), DEFAULT_VECTOR_SIZE);
    assert!(s.get(DEFAULT_VECTOR_SIZE).is_err());
    assert!(s.get(0).is_err());

    for i in 0..DEFAULT_VECTOR_SIZE {
        s.append(i * 2).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(s.get(i).unwrap(), 2 * i);
    }
    assert_eq!(s.size().unwrap(), DEFAULT_VECTOR_SIZE);
    for i in 0..DEFAULT_VECTOR_SIZE {
        s.set_at(i, (3 * i) as u16).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(s.get(i).unwrap(), 3 * i);
        assert_eq!(s.at(i).unwrap(), (3 * i) as u16);
    }
    assert!(s.get(DEFAULT_VECTOR_SIZE).is_err());
    for i in 0..DEFAULT_VECTOR_SIZE {
        s.set(i, 4 * i).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(s.get(i).unwrap(), 4 * i);
    }
}
