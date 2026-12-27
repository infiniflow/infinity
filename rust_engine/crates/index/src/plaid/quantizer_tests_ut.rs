use super::*;

struct Normal(u64);

impl Normal {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_f32(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let u = ((self.0 >> 11) as f64) / ((1u64 << 53) as f64);
        let v = ((self.0.rotate_left(21) >> 11) as f64) / ((1u64 << 53) as f64);
        let u = u.max(1e-12);
        ((-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()) as f32
    }
}

/// C++: `PlaidQuantizerTest.test_train_quantize_dequantize`.
#[test]
fn train_quantize_dequantize() {
    let (nbits, dim, n) = (4u32, 32u32, 256usize);
    let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
    assert_eq!(q.nbits(), nbits);
    assert_eq!(q.embedding_dim(), dim);
    assert_eq!(q.n_buckets(), 16);
    assert_eq!(q.packed_dim(), (dim * nbits).div_ceil(8));

    let mut rng = Normal::new(42);
    let residuals: Vec<f32> = (0..n * dim as usize)
        .map(|_| rng.next_f32() * 0.1)
        .collect();
    q.train(&residuals, n).unwrap();
    let packed = q.quantize(&residuals, n).unwrap();
    assert_eq!(packed.len(), n * q.packed_dim() as usize);

    let centroid_ids = vec![0u32; n];
    let centroids = vec![0f32; dim as usize];
    let mut reconstructed = vec![0f32; n * dim as usize];
    q.dequantize(&centroid_ids, &packed, n, &mut reconstructed, &centroids, 1)
        .unwrap();
    assert!(reconstructed.iter().all(|v| v.is_finite()));
}

/// C++: `PlaidQuantizerTest.test_2bit_quantization`.
#[test]
fn two_bit_quantization() {
    let (nbits, dim, n) = (2u32, 16u32, 64usize);
    let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
    assert_eq!(q.n_buckets(), 4);
    let mut rng = Normal::new(42);
    let residuals: Vec<f32> = (0..n * dim as usize)
        .map(|_| rng.next_f32() * 0.1)
        .collect();
    q.train(&residuals, n).unwrap();
    let packed = q.quantize(&residuals, n).unwrap();
    assert_eq!(packed.len(), n * ((dim * nbits).div_ceil(8) as usize));
}

/// Timing harness for the two halves of a PLAID exact score: building the
/// position LUT (once per query token) and walking embeddings through it
/// (once per candidate token, the hottest loop of a search).
///
/// ```text
/// cargo test --release -p index --lib position_lut_throughput -- --ignored --nocapture
/// ```
#[test]
#[ignore = "bench: timing"]
fn position_lut_throughput() {
    let (nbits, dim) = (4u32, 128u32);
    let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
    let n = 4096usize;
    let residuals: Vec<f32> = (0..n * dim as usize)
        .map(|i| ((i % 37) as f32) * 0.01)
        .collect();
    q.train(&residuals, n).unwrap();
    let packed = q.quantize(&residuals, n).unwrap();
    let query: Vec<f32> = (0..dim).map(|i| i as f32 * 0.5).collect();
    let table = q.ip_distance_table(&query).unwrap();
    let mut lut = vec![0f32; q.packed_dim() as usize * 256];

    let rounds = 20;
    let t0 = std::time::Instant::now();
    for _ in 0..rounds {
        q.build_position_lut(&table, &mut lut).unwrap();
    }
    let build = t0.elapsed() / rounds;

    let mut acc = 0f32;
    let t0 = std::time::Instant::now();
    for _ in 0..rounds {
        for id in 0..n {
            acc += q.single_ip_distance_from_lut(id, &lut, &packed);
        }
    }
    let score = t0.elapsed() / rounds;
    eprintln!(
        "build_position_lut={build:?} score_n={n}={score:?} per_embedding={:?} acc={acc}",
        score / n as u32
    );
}

/// The two speed-ups (one decode per byte value in the build, row-wise LUT
/// indexing in the walk) may only remove work, never change the arithmetic:
/// the reference loops are written out here and compared bit for bit.
///
/// Note the LUT itself is *not* bit-identical to `single_ip_distance`: it
/// sums a byte's keys into `contrib` before adding that to the total, which
/// is the reference's own grouping (and therefore what the C++ produces).
#[test]
fn the_optimised_lut_matches_the_reference_arithmetic() {
    for nbits in [2u32, 4u32] {
        let dim = 16u32;
        let n = 32usize;
        let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
        let residuals: Vec<f32> = (0..n * dim as usize)
            .map(|i| (((i * 7919) % 101) as f32 - 50.0) * 0.037)
            .collect();
        q.train(&residuals, n).unwrap();
        let packed = q.quantize(&residuals, n).unwrap();
        let query: Vec<f32> = (0..dim).map(|i| (i as f32 + 0.25) * 0.5).collect();
        let table = q.ip_distance_table(&query).unwrap();

        let keys_per_byte = (8 / nbits) as usize;
        let n_buckets = q.n_buckets as usize;
        let packed_dim = q.packed_dim as usize;
        let mut expected = vec![0f32; packed_dim * 256];
        for j in 0..packed_dim {
            // The reference stops at the last embedding dimension too: an
            // unaligned width leaves padding keys in the final byte.
            let first = j * keys_per_byte;
            let valid = keys_per_byte.min(dim as usize - first);
            for v in 0..256 {
                let reversed = q.byte_reversed_bits_map[v] as usize;
                let mut contrib = 0.0f32;
                for k in 0..valid {
                    let bucket =
                        q.bucket_weight_indices_lookup[reversed * keys_per_byte + k] as usize;
                    contrib += table[(first + k) * n_buckets + bucket];
                }
                expected[j * 256 + v] = contrib;
            }
        }
        let mut lut = vec![0f32; packed_dim * 256];
        q.build_position_lut(&table, &mut lut).unwrap();
        for (got, want) in lut.iter().zip(&expected) {
            assert_eq!(got.to_bits(), want.to_bits(), "nbits={nbits} LUT");
        }

        for id in 0..n {
            let row = &packed[id * packed_dim..(id + 1) * packed_dim];
            let mut reference = 0.0f32;
            for (j, &byte) in row.iter().enumerate() {
                reference += lut[j * 256 + byte as usize];
            }
            let fast = q.single_ip_distance_from_lut(id, &lut, &packed);
            assert_eq!(
                reference.to_bits(),
                fast.to_bits(),
                "nbits={nbits} id={id}: {reference} vs {fast}"
            );
        }
    }
}

/// A dimension that does not fill its last packed byte leaves padding keys
/// behind. The LUT build has to stop at the last real dimension instead of
/// reading past `ip_table`, and the resulting score must still agree with
/// the direct (byte-unpacking) path, which already stops at `dim`.
#[test]
fn unaligned_dimensions_stay_inside_the_table() {
    for nbits in [2u32, 4u32] {
        for dim in [3u32, 5, 7, 9, 13] {
            let n = 16usize;
            let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
            let residuals: Vec<f32> = (0..n * dim as usize)
                .map(|i| (((i * 37) % 23) as f32 - 11.0) * 0.125)
                .collect();
            q.train(&residuals, n).unwrap();
            let packed = q.quantize(&residuals, n).unwrap();
            assert_eq!(
                packed.len(),
                n * q.packed_dim() as usize,
                "nbits={nbits} dim={dim}"
            );
            let query: Vec<f32> = (0..dim).map(|i| (i as f32 + 0.5) * 0.25).collect();
            let table = q.ip_distance_table(&query).unwrap();
            let mut lut = vec![0f32; q.packed_dim() as usize * 256];
            q.build_position_lut(&table, &mut lut).unwrap();
            for id in 0..n {
                let direct = q.single_ip_distance(id, &table, &packed);
                let fast = q.single_ip_distance_from_lut(id, &lut, &packed);
                assert!(
                    (direct - fast).abs() < 1e-4,
                    "nbits={nbits} dim={dim} id={id}: {direct} vs {fast}"
                );
            }
        }
    }
}

#[test]
fn ip_table_and_position_lut_agree() {
    let (nbits, dim, n) = (4u32, 8u32, 4usize);
    let mut q = PlaidQuantizer::new(nbits, dim).unwrap();
    let residuals: Vec<f32> = (0..n * dim as usize).map(|i| i as f32 * 0.01).collect();
    q.train(&residuals, n).unwrap();
    let packed = q.quantize(&residuals, n).unwrap();
    let query: Vec<f32> = (0..dim).map(|i| i as f32 + 0.5).collect();
    let table = q.ip_distance_table(&query).unwrap();
    let mut lut = vec![0f32; q.packed_dim() as usize * 256];
    q.build_position_lut(&table, &mut lut).unwrap();
    for id in 0..n {
        let direct = q.single_ip_distance(id, &table, &packed);
        let fast = q.single_ip_distance_from_lut(id, &lut, &packed);
        assert!((direct - fast).abs() < 1e-5, "{direct} vs {fast}");
    }
}

#[test]
fn save_and_load_roundtrip() {
    let mut q = PlaidQuantizer::new(4, 8).unwrap();
    let residuals: Vec<f32> = (0..32).map(|i| (i as f32).sin()).collect();
    q.train(&residuals, 4).unwrap();
    let bytes = q.to_bytes();
    let (loaded, used) = PlaidQuantizer::from_bytes(4, 8, &bytes).unwrap();
    assert_eq!(used, bytes.len());
    assert_eq!(loaded.avg_residual(), q.avg_residual());
    assert_eq!(loaded.bucket_cutoffs(), q.bucket_cutoffs());
    assert_eq!(loaded.bucket_weights(), q.bucket_weights());
}
