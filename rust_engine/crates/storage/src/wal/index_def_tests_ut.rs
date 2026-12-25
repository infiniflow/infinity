use super::*;

fn base(t: IndexType, name: &str, col: &str) -> IndexBase {
    IndexBase {
        index_type: t,
        index_name: name.into(),
        index_comment: String::new(),
        file_name: format!("{name}_file"),
        column_names: vec![col.into()],
    }
}

fn roundtrip(def: IndexDef) {
    let mut bytes = Vec::new();
    def.write_adv(&mut bytes);
    let mut r = Reader::new(&bytes);
    assert_eq!(IndexDef::read_adv(&mut r).unwrap(), def);
}

#[test]
fn secondary_is_the_base() {
    roundtrip(IndexDef::Secondary {
        base: base(IndexType::Secondary, "sec", "title"),
        cardinality: 0,
        is_json: false,
    });
}

#[test]
fn fulltext_roundtrips() {
    roundtrip(IndexDef::FullText {
        base: base(IndexType::FullText, "ft", "body"),
        analyzer: "standard".into(),
        flag: 1,
    });
}

#[test]
fn bmp_roundtrips() {
    roundtrip(IndexDef::Bmp {
        base: base(IndexType::Bmp, "sp_idx", "sp"),
        block_size: 16,
        compress_type: 0,
    });
}

#[test]
fn emvb_plaid_smve_roundtrip() {
    roundtrip(IndexDef::Emvb {
        base: base(IndexType::Emvb, "e", "c"),
        residual_pq_subspace_num: 2,
        residual_pq_subspace_bits: 8,
    });
    roundtrip(IndexDef::Plaid {
        base: base(IndexType::Plaid, "p", "c"),
        nbits: 8,
        n_centroids: 4,
        colbertsar_mode: true,
    });
    roundtrip(IndexDef::Smve {
        base: base(IndexType::Smve, "s", "c"),
        width: 2048,
        topk: 8,
    });
}

/// The IVF option is a 32-byte blob with five zero padding bytes; the tail
/// must be zeros, not whatever the struct happened to hold.
#[test]
fn ivf_option_is_the_reference_blob() {
    let def = IndexDef::Ivf {
        base: base(IndexType::Ivf, "ivf_idx", "vec"),
        metric_type: MetricType::L2,
        centroids_num_ratio: 1.0,
        min_points_per_centroid: 32,
        max_points_per_centroid: 256,
        storage_type: IvfStorageType::Plain,
        plain_storage_data_type: EmbeddingDataType::Float,
        scalar_quantization_bits: 0,
        product_quantization_subspace_num: 0,
        product_quantization_subspace_bits: 0,
    };
    let mut bytes = Vec::new();
    def.write_adv(&mut bytes);
    let option = &bytes[bytes.len() - 32..];
    assert_eq!(option.len(), 32);
    assert_eq!(option[0], MetricType::L2 as i8 as u8);
    assert_eq!(&option[1..4], &[0, 0, 0]);
    assert_eq!(&option[16..18], &[0, 5]); // plain + float
    assert_eq!(&option[18..20], &[0, 0]);
    roundtrip(def);
}

#[test]
fn hnsw_roundtrips() {
    roundtrip(IndexDef::Hnsw {
        base: base(IndexType::Hnsw, "vec_idx", "vec"),
        metric_type: MetricType::L2,
        encode_type: HnswEncodeType::Plain,
        build_type: HnswBuildType::Plain,
        m: 16,
        ef_construction: 20,
        block_size: 16,
        lsg: None,
    });
}

/// `IndexHnsw::WriteAdv` appends the `LSGConfig` body after the presence
/// byte: `f32 sample_ratio`, `size_t ls_k`, `f32 alpha`. A frame carrying
/// it used to be rejected outright, which dropped the whole `CreateIndex`
/// command during replay.
#[test]
fn hnsw_lsg_body_roundtrips_and_has_the_reference_layout() {
    let def = IndexDef::Hnsw {
        base: base(IndexType::Hnsw, "vec_idx", "vec"),
        metric_type: MetricType::L2,
        encode_type: HnswEncodeType::Lvq,
        build_type: HnswBuildType::Lsg,
        m: 16,
        ef_construction: 200,
        block_size: 8192,
        lsg: Some(LsgConfig {
            sample_ratio: 0.25,
            ls_k: 7,
            alpha: 0.5,
        }),
    };
    let mut bytes = Vec::new();
    def.write_adv(&mut bytes);
    // Presence byte + `f32 + u64 + f32` = 17 bytes of LSG payload.
    let tail = &bytes[bytes.len() - 17..];
    assert_eq!(tail[0], 1);
    assert_eq!(f32::from_le_bytes(tail[1..5].try_into().unwrap()), 0.25);
    assert_eq!(u64::from_le_bytes(tail[5..13].try_into().unwrap()), 7);
    assert_eq!(f32::from_le_bytes(tail[13..17].try_into().unwrap()), 0.5);
    roundtrip(def);
}
