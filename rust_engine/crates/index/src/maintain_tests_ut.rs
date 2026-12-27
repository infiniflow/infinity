use super::*;

/// A tail that is only accounted for: the trait's contract is the numbers,
/// so a stub is all a unit test needs.
struct Stub {
    pending: usize,
    resident: usize,
}

impl IndexMaintainer for Stub {
    fn kind(&self) -> &'static str {
        "stub"
    }
    fn pending_bytes(&self) -> usize {
        self.pending
    }
    fn resident_bytes(&self) -> usize {
        self.resident
    }
    fn optimize_cost(&self) -> f32 {
        0.0
    }
    fn can_degrade(&self) -> bool {
        true
    }
}

#[test]
fn the_trait_is_object_safe() {
    // The scheduler holds a heterogeneous list of tails, so the surface has
    // to be usable behind a reference.
    let tails: Vec<Box<dyn IndexMaintainer>> = vec![
        Box::new(Stub {
            pending: 1 << 20,
            resident: 0,
        }),
        Box::new(Stub {
            pending: 2 << 20,
            resident: 1 << 20,
        }),
    ];
    let total: usize = tails.iter().map(|t| t.pending_bytes()).sum();
    assert_eq!(total, 3 << 20);
    assert_eq!(tails[1].resident_bytes(), 1 << 20);
    assert!(tails.iter().all(|t| t.can_degrade()));
}
