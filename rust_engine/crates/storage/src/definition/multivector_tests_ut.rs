use super::*;

#[test]
fn type_suffix_round_trips() {
    for (text, want) in [
        ("MULTIVECTOR(FLOAT,4)", MultiVectorCodec::raw()),
        (
            "MULTIVECTOR(FLOAT,4) WITH (STORAGE=F16)",
            MultiVectorCodec {
                storage: MultiVectorStorage::F16,
                ..MultiVectorCodec::raw()
            },
        ),
        (
            "MULTIVECTOR(FLOAT,4) WITH (STORAGE=SCALAR_U8, MIN=-2, MAX=2)",
            MultiVectorCodec::scalar(MultiVectorStorage::ScalarU8, -2.0, 2.0),
        ),
        (
            "MULTIVECTOR(FLOAT,8) WITH (STORAGE=PQ, SUBSPACES=4, BITS=8, TRAIN_TOKENS=1024)",
            MultiVectorCodec {
                storage: MultiVectorStorage::Pq,
                subspaces: 4,
                bits: 8,
                coarse_centroids: 0,
                train_tokens: 1024,
                ..MultiVectorCodec::raw()
            },
        ),
        (
            "MULTIVECTOR(FLOAT,8) WITH (STORAGE=IVFPQ, SUBSPACES=4, BITS=4, \
                 COARSE_CENTROIDS=16, NORMS=TRUE, TRAIN_TOKENS=2048)",
            MultiVectorCodec {
                storage: MultiVectorStorage::IvfPq,
                subspaces: 4,
                bits: 4,
                coarse_centroids: 16,
                norms: true,
                train_tokens: 2048,
                ..MultiVectorCodec::raw()
            },
        ),
    ] {
        assert_eq!(codec_of_type_text(text).unwrap(), want, "{text}");
        let canonical = append_type_suffix(bare_type_text(text), want);
        assert_eq!(codec_of_type_text(&canonical).unwrap(), want, "{canonical}");
    }
    let bare = "MULTIVECTOR(FLOAT,4)";
    let codec = MultiVectorCodec::scalar(MultiVectorStorage::ScalarU16, -1.5, 2.5);
    let text = append_type_suffix(bare, codec);
    assert_eq!(
        text,
        "MULTIVECTOR(FLOAT,4) WITH (STORAGE=SCALAR_U16, MIN=-1.5, MAX=2.5)"
    );
    assert_eq!(codec_of_type_text(&text).unwrap(), codec);
    assert_eq!(bare_type_text(&text), bare);
    let codec = MultiVectorCodec {
        storage: MultiVectorStorage::IvfPq,
        subspaces: 8,
        bits: 8,
        coarse_centroids: 32,
        norms: true,
        train_tokens: 4096,
        ..MultiVectorCodec::raw()
    };
    let text = append_type_suffix(bare, codec);
    assert_eq!(
        text,
        "MULTIVECTOR(FLOAT,4) WITH (STORAGE=IVFPQ, SUBSPACES=8, BITS=8, \
             COARSE_CENTROIDS=32, NORMS=TRUE, TRAIN_TOKENS=4096)"
    );
    assert_eq!(codec_of_type_text(&text).unwrap(), codec);
}

#[test]
fn compact_codecs_shrink_and_approximate_the_raw_row() {
    let dim = 3;
    let rows = vec![vec![0.25, -0.5, 1.0], vec![-1.0, 0.0, 0.75]];
    let raw = MultiVectorCodec::raw();
    let mut raw_body = Vec::new();
    let raw_slot = encode_body(&rows, dim, 6, raw, None, &mut raw_body).unwrap();
    assert_eq!(raw_body.len(), rows.len() * dim * 4);

    for codec in [
        MultiVectorCodec {
            storage: MultiVectorStorage::F16,
            ..MultiVectorCodec::raw()
        },
        MultiVectorCodec {
            storage: MultiVectorStorage::BFloat16,
            ..MultiVectorCodec::raw()
        },
        MultiVectorCodec::scalar(MultiVectorStorage::ScalarU8, -1.0, 1.0),
        MultiVectorCodec::scalar(MultiVectorStorage::ScalarU16, -1.0, 1.0),
    ] {
        let mut body = Vec::new();
        let slot = encode_body(&rows, dim, 6, codec, None, &mut body).unwrap();
        let word = u64::from_le_bytes(slot);
        assert_eq!((word & 0xffff) as usize, rows.len());
        assert_eq!((word >> 16) as usize, 0);
        let width = row_width(dim, 6, codec).unwrap();
        assert_eq!(body.len(), rows.len() * width);
        let mut decoded = Vec::new();
        decode_row_f32(&body, 0, rows.len(), dim, 6, codec, None, &mut decoded).unwrap();
        for (got, want) in decoded.iter().zip(rows.iter().flatten()) {
            assert!(
                (got - *want as f32).abs() < 0.05,
                "{}: {got} vs {want}",
                codec.storage.name()
            );
        }
    }
    let _ = raw_slot;
}

#[test]
fn raw_decode_matches_the_packed_bytes() {
    let dim = 2;
    let rows = vec![vec![1.25, -3.5], vec![0.0, 2.0]];
    let raw = MultiVectorCodec::raw();
    let mut body = Vec::new();
    encode_body(&rows, dim, 6, raw, None, &mut body).unwrap();
    let mut decoded = Vec::new();
    decode_row_f32(&body, 0, 2, dim, 6, raw, None, &mut decoded).unwrap();
    assert_eq!(decoded, vec![1.25, -3.5, 0.0, 2.0]);
}

#[test]
fn scoring_uses_decoded_values() {
    let dim = 2;
    let query = vec![vec![1.0, 2.0]];
    let rows = vec![vec![0.5, 0.5], vec![-1.0, 0.25]];
    let codec = MultiVectorCodec {
        storage: MultiVectorStorage::F16,
        ..MultiVectorCodec::raw()
    };
    let mut body = Vec::new();
    encode_body(&rows, dim, 6, codec, None, &mut body).unwrap();
    let mut scratch = Vec::new();
    let got = score_row(&query, &body, 0, 2, dim, 6, codec, None, &mut scratch).unwrap();
    assert!((got - 1.5).abs() < 1e-3, "{got}");
}

fn sample_tokens(dim: usize, count: usize) -> Vec<Vec<f32>> {
    let mut out = Vec::with_capacity(count);
    let mut state = 0x1234_5678u64;
    for i in 0..count {
        let mut token = Vec::with_capacity(dim);
        for d in 0..dim {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let noise = ((state >> 33) as f32 / (1u64 << 31) as f32) - 0.5;
            token.push((i % 7) as f32 * 0.25 + d as f32 * 0.05 + noise);
        }
        out.push(token);
    }
    out
}

#[test]
fn pq_and_ivfpq_codebooks_round_trip_and_preserve_ranking() {
    let dim = 16;
    let samples = sample_tokens(dim, 96);
    for codec in [
        MultiVectorCodec {
            storage: MultiVectorStorage::Pq,
            subspaces: 4,
            bits: 8,
            coarse_centroids: 0,
            norms: false,
            train_tokens: 256,
            ..MultiVectorCodec::raw()
        },
        MultiVectorCodec {
            storage: MultiVectorStorage::IvfPq,
            subspaces: 4,
            bits: 8,
            coarse_centroids: 16,
            norms: true,
            train_tokens: 256,
            ..MultiVectorCodec::raw()
        },
    ] {
        let codebook = MultiVectorCodebook::train(codec, dim, &samples).unwrap();
        let saved = codebook.codebook_bytes(dim).unwrap();
        let loaded = MultiVectorCodebook::from_codebook_bytes(&saved, codec, dim).unwrap();
        assert_eq!(loaded, codebook);
        let rows: Vec<Vec<f64>> = samples
            .iter()
            .map(|t| t.iter().map(|v| f64::from(*v)).collect())
            .collect();
        let mut body = Vec::new();
        let slot = encode_body(&rows, dim, 6, codec, Some(&loaded), &mut body).unwrap();
        let word = u64::from_le_bytes(slot);
        let count = (word & 0xffff) as usize;
        let offset = (word >> 16) as usize;
        assert_eq!(count, rows.len());
        assert_eq!(body.len(), rows.len() * codec.token_width(dim));
        let mut decoded = Vec::new();
        decode_row_f32(
            &body,
            offset,
            count,
            dim,
            6,
            codec,
            Some(&loaded),
            &mut decoded,
        )
        .unwrap();
        let mut total_error = 0.0f32;
        for (got, want) in decoded.iter().zip(samples.iter().flatten()) {
            total_error += (got - want).abs();
        }
        assert!(
            total_error / (decoded.len() as f32) < 0.25,
            "{} average error too large: {}",
            codec.storage.name(),
            total_error / decoded.len() as f32
        );
        // The token with the highest exact dot product still wins the
        // quantized one-query MaxSim.
        let query = vec![samples[13].clone()];
        let exact_best = samples
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| {
                let da: f32 = samples[13].iter().zip(a.iter()).map(|(x, y)| x * y).sum();
                let db: f32 = samples[13].iter().zip(b.iter()).map(|(x, y)| x * y).sum();
                da.partial_cmp(&db).unwrap()
            })
            .map(|(i, _)| i)
            .unwrap();
        let token_width = codec.token_width(dim);
        let mut best = (0usize, f32::NEG_INFINITY);
        for i in 0..rows.len() {
            let mut row_scratch = Vec::new();
            let row_score = score_row(
                &query,
                &body,
                i * token_width,
                1,
                dim,
                6,
                codec,
                Some(&loaded),
                &mut row_scratch,
            )
            .unwrap();
            if row_score > best.1 {
                best = (i, row_score);
            }
        }
        assert_eq!(
            best.0,
            exact_best,
            "{} ranked the wrong token",
            codec.storage.name()
        );
    }
}

#[test]
fn training_rejects_empty_samples_or_bad_geometry() {
    let codec = MultiVectorCodec {
        storage: MultiVectorStorage::Pq,
        subspaces: 4,
        bits: 8,
        ..MultiVectorCodec::raw()
    };
    assert!(MultiVectorCodebook::train(codec, 8, &[]).is_err());
    assert!(codec.validate_for_dim(6).is_err());
    assert!(MultiVectorCodebook::train(codec, 6, &[vec![0.0; 6]]).is_err());
}

#[test]
fn invalid_options_are_rejected() {
    assert!(parse_type_options("STORAGE=ZLIB").is_err());
    assert!(parse_type_options("STORAGE=SCALAR_U8, MIN=2, MAX=1").is_err());
    assert!(parse_type_options("STORAGE=F16, MIN=-1, MAX=1").is_err());
    assert!(parse_type_options("BOGUS=1").is_err());
    assert!(parse_type_options("STORAGE=PQ, BITS=6").is_err());
    assert!(parse_type_options("STORAGE=PQ, COARSE_CENTROIDS=4").is_err());
    assert!(parse_type_options("STORAGE=F16, SUBSPACES=4").is_err());
    assert!(parse_type_options("STORAGE=IVFPQ, COARSE_CENTROIDS=0").is_err());
}
