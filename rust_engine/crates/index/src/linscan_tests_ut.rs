use super::*;

/// C++: `SparseTestUtil::GenerateDataset` (deterministic stand-in for the
/// reference's `std::random_device` seeding).
fn generate_dataset(nrow: usize, ncol: usize, sparsity: f32) -> Vec<Vec<(u32, f32)>> {
    let nnz = (nrow as f32 * ncol as f32 * sparsity) as usize;
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // Row boundaries: sorted random cut points, cap per row at ncol.
    let mut bounds: Vec<usize> = (0..nrow)
        .map(|_| (next() % (nnz as u64 + 1)) as usize)
        .collect();
    bounds.sort_unstable();
    bounds.push(nnz);
    let mut rows = Vec::with_capacity(nrow);
    for i in 0..nrow {
        let start = bounds[i];
        let end = bounds[i + 1].min(start + ncol);
        let mut used = std::collections::HashSet::new();
        let mut row = Vec::new();
        for j in start..end {
            let index = (next() % ncol as u64) as u32;
            if !used.insert(index) {
                continue;
            }
            let value = ((next() % 20_000) as f32 / 1000.0) - 10.0;
            if value != 0.0 {
                row.push((index, value));
            }
            let _ = j;
        }
        rows.push(row);
    }
    rows
}

fn groundtruth(
    dataset: &[Vec<(u32, f32)>],
    query: &[(u32, f32)],
    topk: usize,
) -> (Vec<u32>, Vec<f32>) {
    let mut hits: Vec<(u32, f32)> = dataset
        .iter()
        .enumerate()
        .map(|(row, vec)| {
            let map: std::collections::HashMap<u32, f32> = vec.iter().copied().collect();
            let score: f32 = query
                .iter()
                .map(|(i, qv)| map.get(i).copied().unwrap_or(0.0) * qv)
                .sum();
            (row as u32, score)
        })
        .filter(|(_, score)| *score > 0.0)
        .collect();
    hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    hits.truncate(topk);
    (
        hits.iter().map(|(id, _)| *id).collect(),
        hits.iter().map(|(_, s)| *s).collect(),
    )
}

/// C++: `LinScanAlgTest.accurate_scan`.
#[test]
fn accurate_scan() {
    let nrow = 1000;
    let ncol = 10_000;
    let dataset = generate_dataset(nrow, ncol, 0.01);
    let queries = generate_dataset(50, ncol, 0.01);
    let mut index = LinScan::new(ncol);
    for (row, vec) in dataset.iter().enumerate() {
        index.insert(vec, row as u32).unwrap();
    }
    for query in &queries {
        let (indices, scores) = index.search_bf(query, 10);
        let (gt_indices, gt_scores) = groundtruth(&dataset, query, 10);
        let n = indices.len().min(gt_indices.len());
        for i in 0..n {
            if gt_scores[i] == 0.0 {
                break;
            }
            assert_eq!(indices[i], gt_indices[i], "rank {i}");
            assert!(
                (scores[i] - gt_scores[i]).abs() <= 1e-6,
                "{} vs {}",
                scores[i],
                gt_scores[i]
            );
        }
    }
}

/// C++: `LinScanAlgTest.approximate_scan`.
#[test]
fn approximate_scan() {
    let nrow = 1000;
    let ncol = 10_000;
    let dataset = generate_dataset(nrow, ncol, 0.01);
    let queries = generate_dataset(50, ncol, 0.01);
    let mut index = LinScan::new(ncol);
    for (row, vec) in dataset.iter().enumerate() {
        index.insert(vec, row as u32).unwrap();
    }
    let budget = (nrow as f32 * ncol as f32 * 0.01 * 0.01) as i64;
    let mut hit = 0usize;
    let mut total = 0usize;
    for query in &queries {
        let (candidates, _, _) = index.search_knn(query, 30, budget);
        let (gt_indices, gt_scores) = groundtruth(&dataset, query, 10);
        let gt_set: std::collections::HashSet<u32> = gt_indices
            .iter()
            .zip(&gt_scores)
            .take_while(|(_, s)| **s != 0.0)
            .map(|(id, _)| *id)
            .collect();
        total += gt_set.len();
        hit += candidates.iter().filter(|id| gt_set.contains(id)).count();
    }
    assert!(hit as f32 >= total as f32 * 0.9, "hit {hit} of {total}");
}

#[test]
fn save_and_load_roundtrip() {
    let mut index = LinScan::new(16);
    index.insert(&[(1, 2.0), (3, -1.0)], 0).unwrap();
    index.insert(&[(1, 0.5), (7, 4.0)], 1).unwrap();
    let bytes = index.to_bytes();
    let loaded = LinScan::from_bytes(&bytes).unwrap();
    assert_eq!(loaded.row_num(), 2);
    let (ids, scores) = loaded.search_bf(&[(1, 1.0)], 2);
    assert_eq!(ids, vec![0, 1]);
    assert_eq!(scores, vec![2.0, 0.5]);
}
