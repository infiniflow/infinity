use super::*;

fn seeded_data(n: usize, dim: usize, seed: u64) -> Vec<f32> {
    let mut state = seed.max(1);
    (0..n * dim)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5
        })
        .collect()
}

#[test]
fn trains_centroids_and_assigns_nearest() {
    let dim = 8u32;
    let data = seeded_data(512, dim as usize, 42);
    let mut c = PlaidGlobalCentroids::new(dim, 4, false).unwrap();
    c.train(8, &data, 512, 4).unwrap();
    assert_eq!(c.n_centroids(), 8);
    assert_eq!(c.centroids_data().len(), 8 * dim as usize);
    assert!(c.quantizer().unwrap().is_trained());

    let mut ids = vec![0u32; 512];
    c.find_nearest_centroids(&data, 512, &mut ids).unwrap();
    // The nearest-centroid assignment must reproduce the k-means means.
    let mut counts = [0usize; 8];
    for &id in &ids {
        counts[id as usize] += 1;
    }
    assert_eq!(counts.iter().sum::<usize>(), 512);
    assert!(counts.iter().all(|&n| n > 0));
    assert_eq!(
        c.find_nearest_centroid(&data[..dim as usize]).unwrap(),
        ids[0]
    );
}

#[test]
fn residuals_reconstruct_the_embedding() {
    let dim = 4u32;
    let data = seeded_data(64, dim as usize, 7);
    let mut c = PlaidGlobalCentroids::new(dim, 4, false).unwrap();
    c.train(8, &data, 64, 2).unwrap();
    let ids = [0u32, 1, 2, 3];
    let mut residuals = vec![0f32; 4 * dim as usize];
    c.compute_residuals(&data, 4, &ids, &mut residuals).unwrap();
    for i in 0..4 {
        let cid = ids[i] as usize;
        for d in 0..dim as usize {
            let centroid = c.centroids_data()[cid * dim as usize + d];
            assert!(
                (residuals[i * dim as usize + d] - (data[i * dim as usize + d] - centroid)).abs()
                    < 1e-6
            );
        }
    }
}

#[test]
fn save_and_load_roundtrip() {
    let dim = 8u32;
    let data = seeded_data(256, dim as usize, 11);
    let mut c = PlaidGlobalCentroids::new(dim, 4, false).unwrap();
    c.train(8, &data, 256, 2).unwrap();
    let bytes = c.to_bytes();
    let (loaded, used) = PlaidGlobalCentroids::from_bytes(dim, 4, false, &bytes).unwrap();
    assert_eq!(used, bytes.len());
    assert_eq!(loaded.n_centroids(), c.n_centroids());
    assert_eq!(loaded.centroids_data(), c.centroids_data());
    assert_eq!(
        loaded.centroid_norms_neg_half(),
        c.centroid_norms_neg_half()
    );
    assert_eq!(
        loaded.quantizer().unwrap().bucket_weights(),
        c.quantizer().unwrap().bucket_weights()
    );
}

#[test]
fn colbertsar_mode_has_no_quantizer() {
    let dim = 8u32;
    let data = seeded_data(64, dim as usize, 3);
    let mut c = PlaidGlobalCentroids::new(dim, 4, true).unwrap();
    c.train(8, &data, 64, 2).unwrap();
    assert!(c.quantizer().is_none());
    assert!(c.is_trained());
}
