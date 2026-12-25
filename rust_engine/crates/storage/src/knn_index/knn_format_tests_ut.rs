use super::*;

#[test]
fn ivf_pq_chunk_roundtrip() {
    let header = IvfChunkHeader {
        row_count: 2,
        embedding_count: 2,
        dimension: 2,
        centroid_count: 1,
    };
    let codebook = IvfPqCodebook {
        real_subspace_centroid_num: 2,
        codewords: vec![1.0, 2.0, 3.0, 4.0],
        subspace_weights: vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
    };
    let parts = vec![IvfPqPart {
        segment_offsets: vec![7, 8],
        last_code_id: 5,
        codes: vec![0x12, 0x34, 0x56, 0x78],
        word_size: 1,
    }];
    let bytes = encode_ivf_pq_chunk(&header, &[0.5, 0.5], &codebook, &parts).unwrap();
    let got = decode_ivf_pq_chunk(&bytes, 1, 4, 6).unwrap();
    assert_eq!(got.header, header);
    assert_eq!(got.centroids, vec![0.5, 0.5]);
    assert_eq!(got.codebook, codebook);
    assert_eq!(got.parts, parts);

    // 16-bit codes use two bytes per word.
    let wide = vec![IvfPqPart {
        segment_offsets: vec![0],
        last_code_id: 1,
        codes: vec![0x01, 0x02],
        word_size: 2,
    }];
    let bytes = encode_ivf_pq_chunk(&header, &[0.5, 0.5], &codebook, &wide).unwrap();
    let got = decode_ivf_pq_chunk(&bytes, 2, 4, 6).unwrap();
    assert_eq!(got.parts, wide);
}

#[test]
fn ivf_pq_chunk_rejects_bad_code_words() {
    let header = IvfChunkHeader {
        row_count: 1,
        embedding_count: 1,
        dimension: 2,
        centroid_count: 1,
    };
    let codebook = IvfPqCodebook {
        real_subspace_centroid_num: 1,
        codewords: vec![0.0, 0.0],
        subspace_weights: vec![0.0],
    };
    // Codes are not a whole number of 2-byte words.
    let bad = vec![IvfPqPart {
        segment_offsets: vec![0],
        last_code_id: 1,
        codes: vec![1, 2, 3],
        word_size: 2,
    }];
    assert!(encode_ivf_pq_chunk(&header, &[0.0, 0.0], &codebook, &bad).is_err());
    // A zero word size is meaningless.
    let zero = vec![IvfPqPart {
        segment_offsets: vec![0],
        last_code_id: 1,
        codes: vec![],
        word_size: 0,
    }];
    assert!(encode_ivf_pq_chunk(&header, &[0.0, 0.0], &codebook, &zero).is_err());
}

#[test]
fn ivf_sq_chunk_roundtrip() {
    let header = IvfChunkHeader {
        row_count: 2,
        embedding_count: 2,
        dimension: 2,
        centroid_count: 1,
    };
    let centroids = [0.5f32, 0.5];
    let a = [1.0f32, 0.0];
    let b = [0.0f32, 1.0];
    let parts = vec![IvfSqPart {
        segment_offsets: vec![3, 4],
        // 8-bit: dim (2) bytes per vector.
        codes: vec![1, 2, 3, 4],
        dot_v_e: vec![0.25, 0.5],
    }];
    let bytes = encode_ivf_sq_chunk(&header, &centroids, &a, &b, &parts, 8).unwrap();
    // 16 header + (1*2 + 2*2) centroids/a/b floats + 4 + 2*4 offsets + 4 codes + 2*4 dots
    assert_eq!(bytes.len(), 16 + 6 * 4 + 4 + 8 + 4 + 8);

    let got = decode_ivf_sq_chunk(&bytes, 8).unwrap();
    assert_eq!(got.header, header);
    assert_eq!(got.centroids, centroids.to_vec());
    assert_eq!(got.common_vec_a, a.to_vec());
    assert_eq!(got.common_vec_b, b.to_vec());
    assert_eq!(got.parts, parts);

    // 4-bit codes halve the code bytes per vector.
    assert_eq!(sq_bytes_per_vector(2, 4), 1);
    assert_eq!(sq_bytes_per_vector(3, 4), 2);
    let ok = IvfSqPart {
        segment_offsets: vec![0, 1],
        codes: vec![0x12, 0x34],
        dot_v_e: vec![0.0, 0.0],
    };
    let bytes =
        encode_ivf_sq_chunk(&header, &centroids, &a, &b, std::slice::from_ref(&ok), 4).unwrap();
    let got = decode_ivf_sq_chunk(&bytes, 4).unwrap();
    assert_eq!(got.parts, vec![ok]);
}

#[test]
fn ivf_sq_chunk_rejects_shape_mismatches() {
    let header = IvfChunkHeader {
        row_count: 1,
        embedding_count: 1,
        dimension: 2,
        centroid_count: 1,
    };
    // Wrong code length for the declared embedding count.
    let bad = vec![IvfSqPart {
        segment_offsets: vec![0],
        codes: vec![1, 2, 3],
        dot_v_e: vec![0.0],
    }];
    assert!(encode_ivf_sq_chunk(&header, &[0.0, 0.0], &[0.0, 0.0], &[0.0, 0.0], &bad, 8).is_err());
    // Wrong shared-vector length.
    assert!(encode_ivf_sq_chunk(&header, &[0.0, 0.0], &[0.0], &[0.0, 0.0], &[], 8).is_err());
    // Truncated input.
    let ok = vec![IvfSqPart {
        segment_offsets: vec![0],
        codes: vec![1, 2],
        dot_v_e: vec![0.0],
    }];
    let bytes =
        encode_ivf_sq_chunk(&header, &[0.0, 0.0], &[0.0, 0.0], &[0.0, 0.0], &ok, 8).unwrap();
    assert!(decode_ivf_sq_chunk(&bytes[..bytes.len() - 1], 8).is_err());
}

#[test]
fn ivf_plain_chunk_roundtrip() {
    let header = IvfChunkHeader {
        row_count: 2,
        embedding_count: 2,
        dimension: 2,
        centroid_count: 2,
    };
    // Two centroids of dimension 2.
    let centroids = [0.0f32, 0.0, 1.0, 1.0];
    let parts = vec![
        IvfPlainPart {
            segment_offsets: vec![0],
            vectors: [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
        },
        IvfPlainPart {
            segment_offsets: vec![1],
            vectors: [3.0f32, 4.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
        },
    ];
    let bytes = encode_ivf_plain_chunk(&header, &centroids, &parts).unwrap();
    // 16 (header) + 2*2*4 (centroids) + (4 + 1*4 + 8) * 2 parts.
    assert_eq!(bytes.len(), 16 + 16 + 16 * 2);
    assert_eq!(&bytes[0..4], &2u32.to_le_bytes()); // row_count
    assert_eq!(&bytes[4..8], &2u32.to_le_bytes()); // embedding_count
    assert_eq!(&bytes[8..12], &2u32.to_le_bytes()); // dimension
    assert_eq!(&bytes[12..16], &2u32.to_le_bytes()); // centroid_count
    assert_eq!(&bytes[16..20], &0.0f32.to_le_bytes()); // first centroid

    let (h, c, p) = decode_ivf_plain_chunk(&bytes, 4).unwrap();
    assert_eq!(h, header);
    assert_eq!(c, centroids.to_vec());
    assert_eq!(p, parts);
}

#[test]
fn ivf_plain_chunk_rejects_bad_centroid_count() {
    let header = IvfChunkHeader {
        row_count: 0,
        embedding_count: 0,
        dimension: 2,
        centroid_count: 3,
    };
    assert!(encode_ivf_plain_chunk(&header, &[0.0f32; 4], &[]).is_err());
}

#[test]
fn ivf_plain_chunk_rejects_truncation() {
    let header = IvfChunkHeader {
        row_count: 1,
        embedding_count: 1,
        dimension: 2,
        centroid_count: 1,
    };
    let parts = vec![IvfPlainPart {
        segment_offsets: vec![0],
        vectors: vec![0u8; 8],
    }];
    let bytes = encode_ivf_plain_chunk(&header, &[0.0f32, 0.0], &parts).unwrap();
    assert!(decode_ivf_plain_chunk(&bytes[..bytes.len() - 1], 4).is_err());
    assert!(decode_ivf_plain_chunk(&bytes[..8], 4).is_err());
}

#[test]
fn vertex_struct_sizes_match_the_measured_cpp_layout() {
    // Measured with g++ on x86_64 SysV (see VERTEX_L0_SIZE).
    assert_eq!(VERTEX_L0_SIZE, 24);
    assert_eq!(VERTEX_LX_SIZE, 4);
    // M = 16 -> Mmax0 = 32, Mmax = 16.
    assert_eq!(level0_stride(VERTEX_L0_SIZE, 32), 152);
    assert_eq!(levelx_stride(VERTEX_LX_SIZE, 16), 68);
}
#[test]
fn mmax_follows_the_cpp_formula() {
    assert_eq!(get_mmax(16), (32, 16));
    assert_eq!(get_mmax(1), (2, 1));
}

#[test]
fn header_is_56_bytes_at_fixed_offsets() {
    let h = HnswHeader::plain(16, 200, 3, 4);
    let bytes = h.encode();
    assert_eq!(bytes.len(), HNSW_HEADER_LEN);
    assert_eq!(&bytes[0..8], &16u64.to_le_bytes()); // M
    assert_eq!(&bytes[8..16], &200u64.to_le_bytes()); // ef_construction
    assert_eq!(&bytes[16..24], &3u64.to_le_bytes()); // cur_vec_num
    assert_eq!(&bytes[24..32], &4u64.to_le_bytes()); // dim
    assert_eq!(&bytes[32..40], &32u64.to_le_bytes()); // Mmax0 = 2M
    assert_eq!(&bytes[40..48], &16u64.to_le_bytes()); // Mmax = M
    assert_eq!(&bytes[48..52], &0i32.to_le_bytes()); // max_layer
    assert_eq!(&bytes[52..56], &0i32.to_le_bytes()); // enterpoint

    let (got, n) = HnswHeader::decode(&bytes).unwrap();
    assert_eq!(n, HNSW_HEADER_LEN);
    assert_eq!(got, h);
}

#[test]
fn ef_construction_is_raised_to_m() {
    // The C++ writer stores max(M, ef_construction).
    let h = HnswHeader::plain(32, 10, 1, 2);
    assert_eq!(h.ef_construction, 32);
    assert_eq!(h.encode().len(), HNSW_HEADER_LEN);
}

#[test]
fn header_decode_rejects_short_buffer() {
    assert!(HnswHeader::decode(&[0u8; 47]).is_err());
}

#[test]
fn vector_region_length() {
    let h = HnswHeader::plain(16, 200, 3, 4);
    assert_eq!(h.vector_region_len(4), 3 * 4 * 4); // 3 vectors, dim 4, f32
    assert_eq!(h.vector_region_len(1), 12);
}

#[test]
fn labels_roundtrip() {
    let labels = [7u32, 0, 12345];
    let bytes = encode_labels(&labels);
    assert_eq!(bytes.len(), 12);
    assert_eq!(&bytes[0..4], &7u32.to_le_bytes());
    assert_eq!(decode_labels(&bytes).unwrap(), labels.to_vec());
    assert!(decode_labels(&bytes[..11]).is_err());
}

#[test]
fn chunk_roundtrip_with_plain_store() {
    let h = HnswHeader::plain(16, 200, 2, 3);
    let vectors: Vec<u8> = (0..6).flat_map(|i| (i as f32).to_le_bytes()).collect();
    // A minimal graph region: u64 layer_sum = 0 (no upper layers), then two
    // level-0 vertex records (cur_vec_num = 2).
    let mut graph = 0u64.to_le_bytes().to_vec();
    graph.extend_from_slice(&vec![0u8; 2 * level0_stride(24, h.mmax0)]);
    let labels = [11u32, 12];
    let file = encode_hnsw_chunk(&h, &vectors, &graph, &labels);
    assert_eq!(
        file.len(),
        HNSW_HEADER_LEN + h.vector_region_len(4) + graph.len() + 8
    );

    let got = decode_hnsw_chunk(&file, 4, 24, 4).unwrap();
    assert_eq!(got.header, h);
    assert_eq!(got.vectors, vectors);
    assert_eq!(got.graph, graph);
    assert_eq!(got.labels, labels.to_vec());
}

#[test]
fn chunk_decode_rejects_truncation() {
    let h = HnswHeader::plain(16, 200, 2, 3);
    let vectors = vec![0u8; 24];
    let mut graph = 0u64.to_le_bytes().to_vec();
    graph.extend_from_slice(&vec![0u8; 2 * level0_stride(24, h.mmax0)]);
    let file = encode_hnsw_chunk(&h, &vectors, &graph, &[1, 2]);
    assert!(decode_hnsw_chunk(&file[..file.len() - 1], 4, 24, 4).is_err());
    // A graph region that is too short for its layer_sum is rejected too.
    let bad_graph = 1u64.to_le_bytes().to_vec();
    let bad = encode_hnsw_chunk(&h, &vectors, &bad_graph, &[1, 2]);
    assert!(decode_hnsw_chunk(&bad, 4, 24, 4).is_err());
}

/// The chunk file the **reference** writes, byte for byte.
///
/// `KnnHnsw::SaveToPtr` (`src/storage/knn_index/knn_hnsw/hnsw_alg.cppm:99`)
/// writes `[M][ef_construction]`, then `DataStore::SaveToPtr`
/// (`data_store.cppm:180`) writes `[cur_vec_num]`, the vec-store meta
/// (`dim` for a plain store), the graph meta (`Mmax0`, `Mmax`, `max_layer`,
/// `enterpoint`), the vector region, the graph region and the labels. The
/// graph region is `GraphStoreInner::SaveToPtr`
/// (`graph_store.cppm:172`): `layer_sum`, the level-0 block, then the
/// upper-layer records **in vertex order**.
#[allow(clippy::too_many_arguments)] // mirrors the C++ `SaveToPtr` layout, one field per argument
fn reference_chunk_bytes(
    m: u64,
    ef_construction: u64,
    cur_vec_num: u64,
    dim: u64,
    mmax0: u64,
    mmax: u64,
    max_layer: i32,
    enterpoint: i32,
    vectors: &[u8],
    level0: &[u8],
    upper: &[u8],
    labels: &[u32],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&m.to_le_bytes());
    out.extend_from_slice(&ef_construction.to_le_bytes());
    out.extend_from_slice(&cur_vec_num.to_le_bytes());
    out.extend_from_slice(&dim.to_le_bytes());
    out.extend_from_slice(&mmax0.to_le_bytes());
    out.extend_from_slice(&mmax.to_le_bytes());
    out.extend_from_slice(&max_layer.to_le_bytes());
    out.extend_from_slice(&enterpoint.to_le_bytes());
    out.extend_from_slice(vectors);
    out.extend_from_slice(
        &((upper.len() / levelx_stride(VERTEX_LX_SIZE, mmax)) as u64).to_le_bytes(),
    );
    out.extend_from_slice(level0);
    out.extend_from_slice(upper);
    out.extend_from_slice(&encode_labels(labels));
    out
}

/// The port's chunk file must be the reference's, field for field.
///
/// The reference reads a chunk with `KnnHnsw::LoadFromPtr`
/// (`hnsw_alg.cppm:600`), which walks the same fields and **aborts** when a
/// single byte is left over (`ptr_end - ptr != 0`). So the port's writer
/// has to produce exactly the byte sequence the reference's writer
/// produces - a chunk that is one field off makes the reference abort
/// instead of reading the index.
#[test]
fn port_chunk_matches_the_reference_layout() {
    let m = 16u64;
    let (mmax0, mmax) = get_mmax(m);
    let cur_vec_num = 3u64;
    let dim = 4u64;
    let max_layer = 1i32;
    let enterpoint = 2i32;

    // Three vectors of four floats each - the reference's vector region is
    // `cur_vec_num * dim * sizeof(float)` bytes.
    let vectors: Vec<u8> = (0..12).flat_map(|i| (i as f32).to_le_bytes()).collect();
    // Vertex 0 has no upper layer, vertex 1 has one, vertex 2 has none:
    // the reference writes the upper records in vertex order.
    let vertices = vec![
        HnswGraphVertex {
            layer_count: 0,
            neighbors_l0: vec![1, 2],
            upper: vec![],
        },
        HnswGraphVertex {
            layer_count: 1,
            neighbors_l0: vec![0, 2],
            upper: vec![vec![0, 2]],
        },
        HnswGraphVertex {
            layer_count: 0,
            neighbors_l0: vec![0, 1],
            upper: vec![],
        },
    ];
    let graph = encode_graph_region(&vertices, mmax0, mmax);
    let labels = [10u32, 11, 12];

    let port = encode_hnsw_chunk_ext(
        m,
        200,
        cur_vec_num,
        mmax0,
        mmax,
        max_layer,
        enterpoint,
        &dim.to_le_bytes(),
        &vectors,
        &graph,
        &labels,
    );

    // The reference's own writer: the same fields, in the same order.
    let l0 = level0_stride(VERTEX_L0_SIZE, mmax0);
    let lx = levelx_stride(VERTEX_LX_SIZE, mmax);
    let mut level0 = Vec::with_capacity(cur_vec_num as usize * l0);
    let mut upper = Vec::new();
    for v in &vertices {
        let mut rec = vec![0u8; l0];
        rec[0..4].copy_from_slice(&v.layer_count.to_le_bytes());
        rec[16..20].copy_from_slice(&(v.neighbors_l0.len() as i32).to_le_bytes());
        for (k, n) in v.neighbors_l0.iter().enumerate() {
            rec[20 + 4 * k..24 + 4 * k].copy_from_slice(&n.to_le_bytes());
        }
        level0.extend_from_slice(&rec);
        for nbrs in &v.upper {
            let mut urec = vec![0u8; lx];
            urec[0..4].copy_from_slice(&(nbrs.len() as i32).to_le_bytes());
            for (k, n) in nbrs.iter().enumerate() {
                urec[4 + 4 * k..8 + 4 * k].copy_from_slice(&n.to_le_bytes());
            }
            upper.extend_from_slice(&urec);
        }
    }
    let reference = reference_chunk_bytes(
        m,
        200,
        cur_vec_num,
        dim,
        mmax0,
        mmax,
        max_layer,
        enterpoint,
        &vectors,
        &level0,
        &upper,
        &labels,
    );

    // The port's file and the reference's file have the same length and the
    // same header.
    assert_eq!(port.len(), reference.len());
    assert_eq!(&port[..56], &reference[..56]);
    // The level-0 records agree on every field the reference reads back:
    // `layer_n_` (offset 0..4) and `neighbor_n_` + the neighbour ids
    // (offset 16..). The `layers_p_` field (offset 8..16) is the one
    // exception: the reference stores the byte offset of the *pointer
    // field* inside the level-0 block (`&v->layers_p_ - graph_.get()`,
    // `graph_store.cppm:190`) and the port stores the offset of the
    // vertex's upper-layer block. The reference overwrites the field with
    // a real pointer when it loads the chunk
    // (`GraphStoreInner::LoadFromPtr`, `graph_store.cppm:387`), so the
    // stored value is never read - but it must not be mistaken for a
    // neighbour id either.
    let port_graph = &port[56 + vectors.len()..];
    let ref_graph = &reference[56 + vectors.len()..];
    assert_eq!(port_graph.len(), ref_graph.len());
    // The graph region opens with the `layer_sum`, then the level-0 block.
    let level0_start = 8;
    for v in 0..cur_vec_num as usize {
        let (p, r) = (level0_start + v * l0, level0_start + v * l0);
        assert_eq!(
            &port_graph[p..p + 4],
            &ref_graph[r..r + 4],
            "layer_n_ of vertex {v}"
        );
        assert_eq!(
            &port_graph[p + 16..p + l0],
            &ref_graph[r + 16..r + l0],
            "neighbours of vertex {v}"
        );
    }
    // The upper-layer records follow, in vertex order, and the label
    // array closes the file.
    // The graph region opens with the `layer_sum`, then the level-0 block.
    let upper_start = 8 + cur_vec_num as usize * l0;
    assert_eq!(
        &port_graph[upper_start..],
        &ref_graph[upper_start..],
        "the upper-layer records and the labels must match"
    );

    // And the port reads the reference's file back exactly, with no byte
    // left over - the reference's own check.
    let decoded = decode_hnsw_chunk_ext(
        &reference,
        8,  // the plain store's meta is the `dim` u64
        16, // a vector is `dim` floats, four bytes each
        VERTEX_L0_SIZE,
        VERTEX_LX_SIZE,
    )
    .unwrap();
    assert_eq!(decoded.m, m);
    assert_eq!(decoded.ef_construction, 200);
    assert_eq!(decoded.cur_vec_num, cur_vec_num);
    assert_eq!(decoded.mmax0, mmax0);
    assert_eq!(decoded.mmax, mmax);
    assert_eq!(decoded.max_layer, max_layer);
    assert_eq!(decoded.enterpoint, enterpoint);
    assert_eq!(decoded.vectors, vectors);
    assert_eq!(decoded.labels, labels.to_vec());
}

/// The reference aborts when a byte is left over, so the port's decoder
/// must not accept a chunk with trailing bytes either.
#[test]
fn port_chunk_decoder_rejects_trailing_bytes() {
    let m = 16u64;
    let (mmax0, mmax) = get_mmax(m);
    let vertices = vec![HnswGraphVertex {
        layer_count: 0,
        neighbors_l0: vec![],
        upper: vec![],
    }];
    let graph = encode_graph_region(&vertices, mmax0, mmax);
    let file = encode_hnsw_chunk_ext(
        m,
        200,
        1,
        mmax0,
        mmax,
        0,
        0,
        &4u64.to_le_bytes(),
        &[0u8; 16],
        &graph,
        &[0u32],
    );
    assert!(decode_hnsw_chunk_ext(&file, 8, 4, VERTEX_L0_SIZE, VERTEX_LX_SIZE).is_ok());
    let mut extra = file.clone();
    extra.push(0);
    assert!(decode_hnsw_chunk_ext(&extra, 8, 4, VERTEX_L0_SIZE, VERTEX_LX_SIZE).is_err());
}

#[test]
fn vertex_strides_follow_the_spec() {
    // x86_64 SysV: sizeof(VertexL0) = 24, sizeof(VertexLX) = 4.
    let h = HnswHeader::plain(16, 200, 1, 4);
    assert_eq!(level0_stride(24, h.mmax0), 24 + 4 * 32);
    assert_eq!(levelx_stride(4, h.mmax), 4 + 4 * 16);
}

#[test]
fn graph_region_roundtrip() {
    let mmax0 = 4u64;
    let mmax = 2u64;
    let vertices = vec![
        HnswGraphVertex {
            layer_count: 1,
            neighbors_l0: vec![1, 2],
            upper: vec![vec![3]],
        },
        HnswGraphVertex {
            layer_count: 0,
            neighbors_l0: vec![0],
            upper: vec![],
        },
        HnswGraphVertex {
            layer_count: 2,
            neighbors_l0: vec![0, 1],
            upper: vec![vec![1], vec![]],
        },
    ];
    let bytes = encode_graph_region(&vertices, mmax0, mmax);
    let l0 = level0_stride(VERTEX_L0_SIZE, mmax0);
    let lx = levelx_stride(VERTEX_LX_SIZE, mmax);
    // u64 layer_sum + 3 level-0 records + (1 + 2) upper records.
    assert_eq!(&bytes[0..8], &3u64.to_le_bytes());
    assert_eq!(bytes.len(), 8 + 3 * l0 + 3 * lx);
    // Vertex 0's level-0 record: layer_n_ = 1, layers_p_ = 0, neighbor_n_ = 2.
    assert_eq!(i32::from_le_bytes(bytes[8..12].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(bytes[16..24].try_into().unwrap()), 0);
    assert_eq!(i32::from_le_bytes(bytes[24..28].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 2);
    // Vertex 1 has no upper layers; vertex 2's block starts after vertex 0's.
    let v2_at = 8 + 2 * l0;
    assert_eq!(
        u64::from_le_bytes(bytes[v2_at + 8..v2_at + 16].try_into().unwrap()),
        lx as u64
    );

    let decoded = decode_graph_region(&bytes, vertices.len(), mmax0, mmax).unwrap();
    assert_eq!(decoded, vertices);
}

/// Reading the graph by offset must agree with decoding it.
///
/// `graph_geometry` is what a loaded index uses: it names each record's
/// address and the reader casts the neighbour ids straight out of the
/// mapping. A mismatch would search the wrong neighbours silently, so every
/// vertex of every layer is compared against the decoded form.
#[test]
fn graph_region_read_by_offset_matches_the_decoded_form() {
    let mmax0 = 4u64;
    let mmax = 2u64;
    let vertices = vec![
        HnswGraphVertex {
            layer_count: 1,
            neighbors_l0: vec![1, 2],
            upper: vec![vec![3]],
        },
        HnswGraphVertex {
            layer_count: 0,
            neighbors_l0: vec![0],
            upper: vec![],
        },
        HnswGraphVertex {
            layer_count: 2,
            neighbors_l0: vec![0, 1],
            upper: vec![vec![1], vec![2]],
        },
        HnswGraphVertex {
            layer_count: 0,
            neighbors_l0: vec![],
            upper: vec![],
        },
    ];
    let bytes = encode_graph_region(&vertices, mmax0, mmax);
    let decoded = decode_graph_region(&bytes, vertices.len(), mmax0, mmax).unwrap();
    let geo = graph_geometry(&bytes, vertices.len(), mmax0, mmax).unwrap();

    assert_eq!(geo.max_layer, 2, "level 0 plus two upper layers");
    // Read every record out of `bytes` the way a mapped reader does.
    let read = |layer: usize, node: usize| -> Vec<u32> {
        let at = if layer == 0 {
            geo.level0_record(node).unwrap()
        } else {
            match geo.upper_record(node, layer, &bytes) {
                Some(at) => at,
                None => return Vec::new(),
            }
        };
        let count_at = if layer == 0 { at + 16 } else { at };
        let count =
            i32::from_le_bytes(bytes[count_at..count_at + 4].try_into().unwrap()).max(0) as usize;
        (0..count)
            .map(|k| {
                let p = count_at + 4 + k * 4;
                u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap())
            })
            .collect()
    };

    for layer in 0..=geo.max_layer {
        for (node, vertex) in decoded.iter().enumerate().take(vertices.len()) {
            let expect: &[u32] = if layer == 0 {
                &vertex.neighbors_l0
            } else {
                vertex.upper.get(layer - 1).map_or(&[], |v| v)
            };
            assert_eq!(read(layer, node), expect, "layer {layer} node {node}");
        }
    }
}

#[test]
fn graph_region_rejects_wrong_length() {
    let bytes = encode_graph_region(&[], 4, 2);
    assert_eq!(bytes, 0u64.to_le_bytes());
    // Declaring a vertex that is not there is a corruption.
    assert!(decode_graph_region(&bytes, 1, 4, 2).is_err());
}

#[test]
fn graph_region_pads_neighbour_slots() {
    let v = vec![HnswGraphVertex {
        layer_count: 0,
        neighbors_l0: vec![7],
        upper: vec![],
    }];
    let bytes = encode_graph_region(&v, 4, 2);
    // The single neighbour is followed by three zeroed slots.
    assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 7);
    assert_eq!(&bytes[32..44], &[0u8; 12]);
}
