use super::*;

fn vectors(n: usize, dims: usize) -> Vec<Vec<f32>> {
    (0..n)
        .map(|i| (0..dims).map(|d| (i * dims + d) as f32).collect())
        .collect()
}

#[tokio::test]
async fn insert_vecs_counts_only_matching_dimensions() {
    let mut handler = HnswHandler::new(3, 8, 32, 32);
    let mut batch = vectors(10, 3);
    batch.push(vec![1.0, 2.0]); // wrong dimension
    assert_eq!(handler.insert_vecs(batch).await, 10);
    assert_eq!(handler.len(), 10);
    assert_eq!(handler.dims(), 3);
}

#[tokio::test]
async fn search_index_honours_the_ef_option() {
    let mut handler = HnswHandler::new(2, 4, 16, 4);
    handler.insert_vecs(vectors(64, 2)).await;
    let query = vec![0.0f32, 0.0];
    let default = handler.search_index(&query, 3, KnnSearchOption::default());
    let wide = handler.search_index(&query, 3, KnnSearchOption { ef: Some(64) });
    assert_eq!(default.len(), 3);
    assert_eq!(wide.len(), 3);
    // The exact three nearest are known for this dense layout.
    let ids: Vec<usize> = wide.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, vec![0, 1, 2]);
    assert!(handler.mem_usage() > 0);
}
