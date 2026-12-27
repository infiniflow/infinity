use super::*;
use crate::spann::source::Memory;

/// Rows under `key`, counted from the leaves.
fn rows_under(tree: &BuiltTree, key: PartitionKey) -> usize {
    let part = tree.get(key).expect("a partition");
    if part.children.is_empty() {
        return part.members.len();
    }
    part.children
        .iter()
        .map(|child| rows_under(tree, *child))
        .sum()
}

/// The format numbers nodes in DFS pre-order (`SPANN_DESIGN.md` §4), and the
/// parallel build hands both children their keys *before* either exists - so
/// this is the property that keeps a parallel tree byte-identical to a serial
/// one. It also checks `subtree_nodes` against the tree actually built.
#[test]
fn keys_are_dfs_preorder() {
    for (n, max) in [(0usize, 8usize), (1, 8), (40, 16), (1500, 16), (1500, 128)] {
        let rows: Vec<(u64, Vec<f32>)> = (0..n)
            .map(|i| {
                (
                    i as u64,
                    vec![
                        (i % 23) as f32,
                        (i % 7) as f32 * 0.5,
                        ((i * 13) % 11) as f32,
                    ],
                )
            })
            .collect();
        let opts = Options {
            max_partition_size: max,
            kmeans_iterations: 3,
            ..Options::default()
        };
        let rot = Rotation::new(3, opts.seed);
        let tree = build_tree(&Memory::new(rows), 3, &opts, &rot);
        assert_eq!(
            tree.partitions.len(),
            subtree_nodes(n, max),
            "n={n} max={max}: the node count is the balanced-bisection one"
        );
        for (i, part) in tree.partitions.iter().enumerate() {
            assert_eq!(part.key as usize, i, "n={n}: partitions are sorted by key");
        }
        for part in &tree.partitions {
            let [left, right] = part.children[..] else {
                continue;
            };
            assert_eq!(left, part.key + 1, "n={n}: the left child is the next key");
            let left_nodes = subtree_nodes(rows_under(&tree, left), max) as PartitionKey;
            assert_eq!(
                right,
                left + left_nodes,
                "n={n}: the right child starts past the whole left subtree"
            );
        }
        let leaves = tree.leaves().map(|p| p.members.len()).sum::<usize>();
        assert_eq!(leaves, n, "n={n}: every row is in exactly one leaf");
    }
}

/// Two builds of the same rows are the same tree, whether or not the build
/// forked (the scheduling must not reach the output).
#[test]
fn the_tree_does_not_depend_on_scheduling() {
    let rows: Vec<(u64, Vec<f32>)> = (0..2000)
        .map(|i| {
            let c = i % 13;
            (
                i as u64,
                vec![(c * 20) as f32, (i % 97) as f32, ((i * 7) % 89) as f32],
            )
        })
        .collect();
    let opts = Options {
        max_partition_size: 32,
        kmeans_iterations: 4,
        ..Options::default()
    };
    let rot = Rotation::new(3, opts.seed);
    let a = build_tree(&Memory::new(rows.clone()), 3, &opts, &rot);
    let b = build_tree(&Memory::new(rows), 3, &opts, &rot);
    assert_eq!(a.height, b.height);
    assert_eq!(a.partitions.len(), b.partitions.len());
    for (x, y) in a.partitions.iter().zip(&b.partitions) {
        assert_eq!(x.key, y.key);
        assert_eq!(x.level, y.level);
        assert_eq!(x.centroid, y.centroid);
        assert_eq!(x.children, y.children);
        let ids = |p: &Partition| p.members.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(ids(x), ids(y));
    }
}
