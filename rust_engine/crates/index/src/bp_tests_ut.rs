use super::*;
use std::collections::HashSet;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// C++: `cost_func` (posting gaps in log2).
fn cost_func(fwd: &[Vec<u32>], query_n: usize, permutation: Option<&[u32]>) -> i64 {
    let mut last = vec![-1i32; query_n];
    let mut cost = 0i64;
    let n = permutation.map(|p| p.len()).unwrap_or(fwd.len());
    for i in 0..n {
        let doc = permutation.map(|p| p[i] as usize).unwrap_or(i);
        for &term in &fwd[doc] {
            let term = term as usize;
            if last[term] != -1 {
                cost += (i as i32 - last[term]).ilog2() as i64;
            }
            last[term] = i as i32;
        }
    }
    cost
}

/// C++: `GenerateFwd` (random boundaries, unique terms per row).
fn generate_fwd(data_n: usize, query_n: usize, edge_n: usize) -> Vec<Vec<u32>> {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut indices: Vec<usize> = (0..data_n.saturating_sub(1))
        .map(|_| (rng.next() % (edge_n as u64 + 1)) as usize)
        .collect();
    indices.push(0);
    indices.push(edge_n);
    indices.sort_unstable();
    let mut fwd = Vec::with_capacity(data_n);
    for i in 0..data_n {
        let count = indices[i + 1].saturating_sub(indices[i]).min(query_n);
        let mut seen = HashSet::new();
        let mut posting = Vec::with_capacity(count);
        while posting.len() < count {
            let term = (rng.next() % query_n as u64) as u32;
            if seen.insert(term) {
                posting.push(term);
            }
        }
        fwd.push(posting);
    }
    fwd
}

/// C++: `BPReorderingTest.test1`.
#[test]
fn reordering_does_not_increase_cost() {
    let data_n = 1000;
    let query_n = 1000;
    let edge_n = data_n * query_n / 10;
    let fwd = generate_fwd(data_n, query_n, edge_n);
    let mut bp = BpReordering::new(query_n as i32);
    bp.set_terminate_length(4);
    for doc in &fwd {
        bp.add_doc(doc);
    }
    let reorder = bp.reorder();
    let old_cost = cost_func(&fwd, query_n, None);
    let new_cost = cost_func(&fwd, query_n, Some(&reorder));
    assert!(new_cost <= old_cost, "{new_cost} > {old_cost}");
}

/// C++: `BPReorderingTest.test2` — skipped when the reference's CSR
/// fixture is absent, like the C++ test.
#[test]
fn reordering_on_the_small_csr_when_present() {
    let path = std::path::Path::new("test/data/benchmark/splade/base_small.csr");
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    // `SparseMatrix::Load`: i64 nrow, i64 ncol, i64 nnz, i64 indptr[],
    // i32 indices[], f32 data[].
    let i64_at = |at: usize| i64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize;
    let nrow = i64_at(0);
    let ncol = i64_at(8);
    let nnz = i64_at(16);
    let indptr_at = 24;
    let indices_at = indptr_at + (nrow + 1) * 8;
    let data_at = indices_at + nnz * 4;
    assert!(bytes.len() >= data_at + nnz * 4);
    let mut fwd = Vec::with_capacity(nrow);
    for row in 0..nrow {
        let start = i64_at(indptr_at + row * 8);
        let end = i64_at(indptr_at + (row + 1) * 8);
        let mut posting = Vec::with_capacity(end - start);
        for i in start..end {
            posting.push(u32::from_le_bytes(
                bytes[indices_at + i * 4..indices_at + i * 4 + 4]
                    .try_into()
                    .unwrap(),
            ));
        }
        fwd.push(posting);
    }
    let _ = data_at;
    let old_cost = cost_func(&fwd, ncol, None);
    let mut bp = BpReordering::new(ncol as i32);
    for doc in &fwd {
        bp.add_doc(doc);
    }
    let reorder = bp.reorder();
    let new_cost = cost_func(&fwd, ncol, Some(&reorder));
    assert!(new_cost <= old_cost, "{new_cost} > {old_cost}");
}
