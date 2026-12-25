use super::*;

struct MemPages {
    pages: HashMap<u64, PageMeta>,
    slots: HashMap<u64, Vec<Member>>,
}

impl PageSource for MemPages {
    fn page(&self, key: u64) -> Option<PageMeta> {
        self.pages.get(&key).cloned()
    }

    fn slots(&self, key: u64) -> Option<Vec<Member>> {
        self.slots.get(&key).cloned()
    }
}

const DIM: usize = 8;

/// A root over `leaves` published leaves of `per_leaf` rows each, every
/// leaf's centroid on its own axis so a vector routes to one of them.
fn published_tree(leaves: u64, per_leaf: usize) -> MemPages {
    capped_tree(leaves, per_leaf, 2)
}

/// [`published_tree`] with the root at `root_level` - the cap a sideways
/// split needs (`MAX_DEPTH`).
///
/// The centroids are far apart on purpose (`100` on its own axis): the rows
/// a test appends can then cluster **around** one leaf without a rival
/// centroid becoming the nearer one.
fn capped_tree(leaves: u64, per_leaf: usize, root_level: u32) -> MemPages {
    let opts = Options::default();
    let rot = Rotation::new(DIM, opts.seed);
    let mut pages = HashMap::new();
    let mut slots = HashMap::new();
    let mut children = Vec::new();
    for leaf in 0..leaves {
        let key = leaf + 1;
        children.push(key);
        let centroid: Vec<f32> = (0..DIM)
            .map(|d| if d as u64 == leaf { 100.0 } else { 0.0 })
            .collect();
        let rot_centroid = rot.apply(&centroid);
        let members: Vec<Member> = (0..per_leaf)
            .map(|i| Member {
                id: leaf * per_leaf as u64 + i as u64,
                code: quantize::encode(&rot, &rot_centroid, &centroid),
            })
            .collect();
        pages.insert(
            key,
            PageMeta {
                key,
                level: 1,
                centroid,
                radius: 1.0,
                children: Vec::new(),
                count: per_leaf,
            },
        );
        slots.insert(key, members);
    }
    pages.insert(
        0,
        PageMeta {
            key: 0,
            level: root_level,
            centroid: vec![0.0; DIM],
            radius: 1.0,
            children,
            count: 0,
        },
    );
    MemPages { pages, slots }
}

/// The budgets are not advice: the clean cache evicts pages it cannot hold,
/// and the dirty side refuses rows once its bytes are spent. This is what
/// keeps a checkpoint's heap a function of the batch, not of the segment.
#[test]
fn the_budgets_bound_the_cache_and_the_delta() {
    let opts = Options {
        max_partition_size: 16,
        min_partition_size: 4,
        ..Options::default()
    };
    let src = published_tree(64, 8);
    let rot = Rotation::new(DIM, opts.seed);
    let (budget, max_dirty) = (512usize, 4 * 1024usize);
    let mut tree = PageTree::new(DIM, opts, rot, &src, 0, 1000, budget, max_dirty).unwrap();

    let mut full_at = None;
    for i in 0..5_000u64 {
        // One row into every leaf in turn: the descent has to visit (and
        // therefore cache) all 64 pages, which a 512 B budget cannot hold.
        let leaf = i % 64;
        let vector = src.pages.get(&(leaf + 1)).unwrap().centroid.clone();
        match tree.insert(1_000_000 + i, &vector) {
            Ok(()) => {}
            Err(PageTreeError::Full) => {
                full_at = Some(i);
                break;
            }
            Err(other) => panic!("unexpected {other:?}"),
        }
    }

    assert!(tree.evictions() > 0, "a 512 B clean budget has to evict");
    assert!(
        tree.resident_bytes() <= budget + max_dirty,
        "cache holds {} B, budget {} + dirty {}",
        tree.resident_bytes(),
        budget,
        max_dirty
    );
    let full_at = full_at.expect("a 4 KiB dirty budget has to refuse rows");
    assert!(full_at > 0, "the tree took some rows before it filled up");
    // What was taken is still publishable: the refusal is a boundary, not a
    // failure of the rows already inside.
    assert!(tree.is_dirty());
    assert!(
        tree.to_spann_delta().is_some(),
        "the accepted rows are a delta"
    );
}

/// A page is written with a radius that reaches **everything it names**.
///
/// The reader prunes a subtree on `|q − centroid| − radius`
/// (`search::radius_lower`), so a leaf whose sphere is tighter than its own
/// members hides them from a tight `k` and shows them at a loose one - the
/// soak lane answered `SPANN self-query 2791` without a row that sat in
/// `leaf 247` at `radius = 0.6232`, `|q − centroid| = 1.3692`. The rows here
/// land on one leaf, deliberately further from its centroid than the
/// fixture's published radius, and a fixup pass with **no source at all**
/// settles them - the dequantized path, which has to widen for the error it
/// cannot see.
#[test]
fn a_delta_page_bounds_every_row_it_names() {
    let opts = Options {
        max_partition_size: 64,
        min_partition_size: 2,
        ..Options::default()
    };
    let src = published_tree(2, 4);
    let rot = Rotation::new(DIM, opts.seed);
    let mut tree =
        PageTree::new(DIM, opts, rot, &src, 0, 1000, 1 << 20, 1 << 20).expect("fixture opens");
    let mut appended: Vec<(u64, Vec<f32>)> = Vec::new();
    for i in 0..6u64 {
        // Leaf 1's centroid is `[100, 0, …]`, so these sit 3–8 away from it
        // while the fixture publishes `radius = 1.0`.
        let mut vector = vec![0.0f32; DIM];
        vector[0] = 103.0 + i as f32;
        let id = 1_000 + i;
        tree.insert(id, &vector).expect("the row is taken");
        appended.push((id, vector));
    }
    tree.run_fixups(None, 8);
    let delta = tree
        .to_spann_delta()
        .expect("the appended rows are a delta");
    let all = delta.partitions();
    for part in all {
        if part.level <= 1 {
            let reach = part
                .members
                .iter()
                .fold(0.0f32, |reach, member| reach.max(member.code.norm));
            assert!(
                part.radius + 1e-4 >= reach,
                "leaf {} claims radius {}, its codes reach {reach}",
                part.key,
                part.radius
            );
        }
        for (id, vector) in &appended {
            if part.members.iter().any(|member| member.id == *id) {
                let distance = l2_sq(vector, &part.centroid).sqrt();
                assert!(
                    part.radius + 1e-4 >= distance,
                    "leaf {} claims radius {} but holds row {id} at {distance}",
                    part.key,
                    part.radius
                );
            }
        }
        if part.level > 1 {
            for child in &part.children {
                let Some(child) = all.iter().find(|part| part.key == *child) else {
                    continue;
                };
                let bound = l2_sq(&part.centroid, &child.centroid).sqrt() + child.radius;
                assert!(
                    part.radius + 1e-4 >= bound,
                    "branch {} claims radius {} but child {} reaches {bound}",
                    part.key,
                    part.radius,
                    child.key
                );
            }
        }
    }
}

/// At the height cap a split cannot add a level: the second half becomes a
/// **sibling** under the same parent, so `MAX_DEPTH` bounds the descent and
/// the size limit keeps applying. (`IncIndex`'s version of this is
/// `a_leaf_at_the_depth_cap_splits_sideways`; the page-backed writer has its
/// own parent map, so it is a separate path.)
#[test]
fn a_split_at_the_height_cap_moves_the_second_half_sideways() {
    let opts = Options {
        max_partition_size: 16,
        min_partition_size: 4,
        kmeans_iterations: 8,
        ..Options::default()
    };
    let src = capped_tree(4, 8, MAX_DEPTH);
    let rot = Rotation::new(DIM, opts.seed);
    let mut tree = PageTree::new(DIM, opts.clone(), rot, &src, 0, 1000, 1 << 20, 1 << 20)
        .expect("the fixture opens");
    assert_eq!(tree.height(), MAX_DEPTH, "the fixture sits at the cap");

    // Twelve rows in two tight groups around leaf 1's centroid: 8 + 12 is
    // past `max_partition_size`, and the two groups give the split a real
    // cut to make.
    let mut appended = Vec::new();
    for i in 0..12u64 {
        let offset = if i % 2 == 0 { -6.0 } else { 6.0 };
        let mut vector = vec![0.0f32; DIM];
        vector[0] = 100.0 + offset;
        vector[1] = (i as f32) * 0.5;
        let id = 1_000 + i;
        tree.insert(id, &vector).expect("the row is taken");
        appended.push(id);
    }
    tree.run_fixups(None, usize::MAX);

    assert_eq!(tree.height(), MAX_DEPTH, "a sideways split adds no level");
    let dirty = tree.dirty_keys();
    assert_eq!(
        dirty.len(),
        3,
        "the leaf, its sibling and the parent are the write: {dirty:?}"
    );
    // The parent gained exactly one child, and the two leaves it now holds
    // spread the 20 rows instead of one leaf keeping all of them.
    let root_children = src.pages.get(&0).unwrap().children.len();
    let delta = tree.to_spann_delta().expect("the moved pages are a delta");
    assert_eq!(
        delta.partitions().len(),
        3,
        "one partition per dirty page, the parent included"
    );
    let leaves: Vec<&Partition> = delta.partitions().iter().filter(|p| p.is_leaf()).collect();
    assert_eq!(leaves.len(), 2, "the split leaf and its sibling");
    assert!(
        leaves
            .iter()
            .all(|p| p.members.len() <= opts.max_partition_size),
        "both halves stay under the size limit: {:?}",
        leaves.iter().map(|p| p.members.len()).collect::<Vec<_>>()
    );
    let mut ids: Vec<u64> = leaves
        .iter()
        .flat_map(|p| p.members.iter().map(|m| m.id))
        .collect();
    ids.sort_unstable();
    let mut want: Vec<u64> = (0..8).chain(appended.iter().copied()).collect();
    want.sort_unstable();
    assert_eq!(ids, want, "every row of the leaf, once");
    assert_eq!(
        root_children + 1,
        delta
            .partitions()
            .iter()
            .find(|p| !p.is_leaf())
            .map(|p| p.children.len())
            .expect("the parent is in the delta"),
        "the parent lists the old children plus the sibling"
    );
}

/// A parent already at `FANOUT` has no room for a sibling, so the sideways
/// split is refused and the leaf keeps its rows: the alternative - growing a
/// level - is what `MAX_DEPTH` exists to prevent.
#[test]
fn a_full_parent_refuses_the_sideways_split_and_keeps_the_rows() {
    let opts = Options {
        max_partition_size: 16,
        min_partition_size: 4,
        ..Options::default()
    };
    let src = capped_tree(FANOUT as u64, 8, MAX_DEPTH);
    let rot = Rotation::new(DIM, opts.seed);
    let mut tree = PageTree::new(DIM, opts.clone(), rot, &src, 0, 1000, 1 << 20, 1 << 20)
        .expect("the fixture opens");

    let mut appended = Vec::new();
    for i in 0..12u64 {
        let mut vector = vec![0.0f32; DIM];
        vector[0] = 100.0 + if i % 2 == 0 { -6.0 } else { 6.0 };
        vector[1] = (i as f32) * 0.5;
        tree.insert(5_000 + i, &vector).expect("the row is taken");
        appended.push(5_000 + i);
    }
    tree.run_fixups(None, usize::MAX);

    assert_eq!(tree.height(), MAX_DEPTH, "no level was added");
    let delta = tree.to_spann_delta().expect("the leaf is still a delta");
    let mut ids: Vec<u64> = delta
        .partitions()
        .iter()
        .filter(|p| p.is_leaf())
        .flat_map(|p| p.members.iter().map(|m| m.id))
        .collect();
    ids.sort_unstable();
    let mut want: Vec<u64> = (0..8).chain(appended.iter().copied()).collect();
    want.sort_unstable();
    assert_eq!(ids, want, "every row stayed, none was dropped");
}

/// A deep tree whose root `level` is stale (delta splits wrote leaves as
/// `level=2` without updating ancestors): the max-depth decision must use
/// the real parent-chain depth, so the split is sideways rather than
/// adding a level beyond `MAX_DEPTH`.
#[test]
fn a_stale_root_level_cannot_hide_the_real_depth_cap() {
    let opts = Options {
        max_partition_size: 16,
        min_partition_size: 4,
        ..Options::default()
    };
    let rot = Rotation::new(DIM, opts.seed);
    let mut pages = HashMap::new();
    let mut slots = HashMap::new();
    let leaf_key = (MAX_DEPTH - 1) as u64; // depth 8 from root 0
    for key in 0..leaf_key {
        let children = vec![key + 1];
        pages.insert(
            key,
            PageMeta {
                key,
                // Deliberately stale: looks like a two-level tree.
                level: 2,
                centroid: vec![0.0; DIM],
                radius: 0.0,
                children,
                count: 0,
            },
        );
    }
    let centroid: Vec<f32> = (0..DIM).map(|d| if d == 0 { 100.0 } else { 0.0 }).collect();
    let rot_centroid = rot.apply(&centroid);
    let members: Vec<Member> = (0..8u64)
        .map(|i| Member {
            id: 100 + i,
            code: quantize::encode(&rot, &rot_centroid, &centroid),
        })
        .collect();
    pages.insert(
        leaf_key,
        PageMeta {
            key: leaf_key,
            level: 1,
            centroid,
            radius: 1.0,
            children: Vec::new(),
            count: members.len(),
        },
    );
    slots.insert(leaf_key, members);
    let src = MemPages { pages, slots };
    let mut tree = PageTree::new(DIM, opts.clone(), rot, &src, 0, 10_000, 1 << 20, 1 << 20)
        .expect("the deep fixture opens");
    assert_eq!(tree.height(), 2, "the root level is stale");
    for i in 0..12u64 {
        let mut vector = vec![0.0f32; DIM];
        vector[0] = 100.0 + if i % 2 == 0 { -6.0 } else { 6.0 };
        vector[1] = i as f32 * 0.5;
        tree.insert(5_000 + i, &vector).expect("row accepted");
    }
    assert_eq!(
        tree.leaf_depth(leaf_key),
        MAX_DEPTH - 1,
        "the parent chain still measures the real depth"
    );
    tree.run_fixups(None, usize::MAX);
    let parent = tree.pages.get(&(leaf_key - 1)).expect("parent loaded");
    assert_eq!(
        parent.children.len(),
        2,
        "sideways split added a sibling to the real parent"
    );
    let leaf = tree.pages.get(&leaf_key).expect("kept leaf loaded");
    assert!(
        leaf.children.is_empty(),
        "the overflowing leaf must stay a leaf, not add a level"
    );
}
