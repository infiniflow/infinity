use super::*;
use crate::spann::{Encode, Options, SpannIndex};
use crate::vector::Metric;

#[test]
fn mem_store_exposes_the_built_tree() {
    let rows: Vec<(u64, Vec<f32>)> = (0..300)
        .map(|i| (i as u64, vec![(i % 30) as f32, (i / 30) as f32, 1.0]))
        .collect();
    let opts = Options {
        metric: Metric::L2,
        max_partition_size: 32,
        encode: Encode::Rabitq,
        ..Options::default()
    };
    let index = SpannIndex::build(rows, opts).unwrap();
    let store = index.store();
    assert_eq!(store.len(), 300);
    assert!(store.height() >= 2);
    assert!(store.partition(store.root()).is_some());
    assert!(store.partition(999).is_none());
    assert!(store.partitions().len() >= 2);
}
