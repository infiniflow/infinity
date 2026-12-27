use super::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// C++: `LoserTreeTest::MultiWayMerge`.
fn multi_way_merge(num_size: usize, loser_num: usize, max_val: u64) {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut numbers = Vec::with_capacity(num_size);
    let mut loser: Vec<Vec<u64>> = vec![Vec::new(); loser_num];
    for _ in 0..num_size {
        let val = rng.next() % max_val;
        numbers.push(val);
        let source = (rng.next() % loser_num as u64) as usize;
        loser[source].push(val);
    }
    for run in &mut loser {
        run.sort_unstable();
    }
    let mut pos = vec![0usize; loser_num];
    let mut tree: LoserTree<u64, _> = LoserTree::new(loser_num as u32, |a: &u64, b: &u64| a < b);
    for (source, run) in loser.iter().enumerate() {
        if let Some(key) = run.first() {
            tree.insert_start(Some(key), source as u32, false);
        } else {
            tree.insert_start(None, source as u32, true);
        }
        pos[source] += 1;
    }
    tree.init();
    let mut merged = Vec::with_capacity(num_size);
    while let Some(source) = tree.top_source() {
        let key = tree.top_key();
        merged.push(key);
        let source = source as usize;
        let at = pos[source];
        if at < loser[source].len() {
            tree.delete_top_insert(Some(&loser[source][at]), false);
        } else {
            tree.delete_top_insert(None, true);
        }
        pos[source] += 1;
    }
    numbers.sort_unstable();
    assert_eq!(merged, numbers);
}

/// C++: `LoserTreeTest.BasicMerge1`.
#[test]
fn basic_merge_1() {
    multi_way_merge(10, 3, 30);
}

/// C++: `LoserTreeTest.BasicMerge2`.
#[test]
fn basic_merge_2() {
    multi_way_merge(10, 12, 30);
}

/// C++: `LoserTreeTest.BasicMerge3`.
#[test]
fn basic_merge_3() {
    multi_way_merge(1000, 200, 10_000);
}

/// C++: `LoserTreeTest.BasicMerge4`.
#[test]
fn basic_merge_4() {
    multi_way_merge(1000, 2000, 10_000);
}

#[test]
fn round_up_matches_the_reference() {
    assert_eq!(round_up_to_power_of_two(3), 4);
    assert_eq!(round_up_to_power_of_two(1), 1);
    assert_eq!(round_up_to_power_of_two(5), 8);
}
