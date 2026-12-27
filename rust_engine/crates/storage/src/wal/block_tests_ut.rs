use super::*;
use crate::wal::ddl_def::SparseStoreType;

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn flat(logical_type: LogicalType, values: ColumnValues) -> BlockColumn {
    BlockColumn::new(
        DataType {
            logical_type,
            type_info: TypeInfo::None,
        },
        values,
    )
}

fn embedding_type(logical_type: LogicalType, elem: EmbeddingDataType, dim: i32) -> DataType {
    DataType {
        logical_type,
        type_info: TypeInfo::Embedding {
            element_type: elem,
            dimension: dim,
        },
    }
}

#[test]
fn one_int_column_matches_the_reference_block() {
    // The block portion of the captured `Append` for `ix(id int)` with one
    // row `7` (payload offset 51..70).
    let expected = hex("01000000030101000000070000000020000001");
    let block = encode_block(&[flat(LogicalType::Integer, ColumnValues::Ints(vec![7]))]);
    assert_eq!(block, expected);
}

#[test]
fn int_and_varchar_matches_the_reference_block() {
    // `ix(id int, name varchar)` with one row `(7, "aa")`: the block
    // portion of the captured payload (offset 51..101).
    let expected = hex("02000000030101000000070000000020000001\
             09010100000002000061610000000000000000000000\
             000000000020000001");
    let block = encode_block(&[
        flat(LogicalType::Integer, ColumnValues::Ints(vec![7])),
        flat(LogicalType::Varchar, ColumnValues::varchars(&[Some("aa")])),
    ]);
    assert_eq!(block, expected);
}

/// Each fixture is the reference's block for one row of one column, as
/// captured from the reference `wal.log` with a one-column table per type.
#[test]
fn every_type_matches_the_reference_block() {
    let cases: Vec<(&str, BlockColumn)> = vec![
            (
                "01000000000301000000010020000001",
                flat(LogicalType::Boolean, ColumnValues::Bools(vec![true])),
            ),
            (
                "01000000010101000000010020000001",
                flat(LogicalType::TinyInt, ColumnValues::TinyInts(vec![1])),
            ),
            (
                "0100000002010100000002000020000001",
                flat(LogicalType::SmallInt, ColumnValues::SmallInts(vec![2])),
            ),
            (
                "0100000004010100000004000000000000000020000001",
                flat(LogicalType::BigInt, ColumnValues::I64(vec![4])),
            ),
            (
                "010000000701010000000000c03f0020000001",
                flat(LogicalType::Float, ColumnValues::F32(vec![1.5])),
            ),
            (
                "0100000008010100000000000000000004400020000001",
                flat(LogicalType::Double, ColumnValues::F64(vec![2.5])),
            ),
            (
                "01000000200101000000003e0020000001",
                flat(LogicalType::Float16, ColumnValues::Half(vec![0x3e00])),
            ),
            (
                "0100000021010100000020400020000001",
                flat(LogicalType::BFloat16, ColumnValues::Half(vec![0x4020])),
            ),
            (
                "0100000009010100000003000061626300000000000000000000000000000020000001",
                flat(
                    LogicalType::Varchar,
                    ColumnValues::varchars(&[Some("abc")]),
                ),
            ),
            (
                "010000000a01010000000c4d00000020000001",
                flat(LogicalType::Date, ColumnValues::Ints(vec![19724])),
            ),
            (
                "010000000b0101000000252b00000020000001",
                flat(LogicalType::Time, ColumnValues::Ints(vec![11045])),
            ),
            (
                "010000000c01010000000c4d0000252b00000020000001",
                flat(
                    LogicalType::DateTime,
                    ColumnValues::DateTimes(vec![(19724, 11045)]),
                ),
            ),
            (
                "010000000d01010000000c4d0000252b00000020000001",
                flat(
                    LogicalType::Timestamp,
                    ColumnValues::DateTimes(vec![(19724, 11045)]),
                ),
            ),
            (
                "010000002301010000001700000000000000000000000000000017000000170000000364617461000c0000001061000100000000000020000001",
                flat(
                    LogicalType::Json,
                    ColumnValues::jsons(&[Some(&hex(
                        "170000000364617461000c000000106100010000000000",
                    )[..])]),
                ),
            ),
            (
                "0100000017050400000001010000000000803f0000004000004040000080400020000001",
                BlockColumn::embedding(
                    embedding_type(LogicalType::Embedding, EmbeddingDataType::Float, 4),
                    1,
                    hex("0000803f000000400000404000008040"),
                ),
            ),
            (
                "010000001c050400000001010000000100000000000000100000000000803f0000004000004040000080400020000001",
                BlockColumn::new(
                    embedding_type(LogicalType::Tensor, EmbeddingDataType::Float, 4),
                    ColumnValues::tensors(&[Some((
                        1,
                        hex("0000803f000000400000404000008040"),
                    ))]),
                ),
            ),
            (
                "0100000022050200000001010000000200000000000000100000000000803f0000004000004040000080400020000001",
                BlockColumn::new(
                    embedding_type(LogicalType::MultiVector, EmbeddingDataType::Float, 2),
                    ColumnValues::tensors(&[Some((
                        2,
                        hex("0000803f000000400000404000008040"),
                    ))]),
                ),
            ),
            (
                "010000001e05030800000000000000000101000000020000000000000000000000000000001000000001000000030000000000003f0000803e0020000001",
                BlockColumn::new(
                    DataType {
                        logical_type: LogicalType::Sparse,
                        type_info: TypeInfo::Sparse {
                            data_type: EmbeddingDataType::Float,
                            index_type: EmbeddingDataType::Int32,
                            dimension: 8,
                            store_type: SparseStoreType::Sort,
                        },
                    },
                    ColumnValues::sparses(&[Some((
                        2,
                        hex("0100000003000000"),
                        hex("0000003f0000803e"),
                    ))]),
                ),
            ),
        ];
    for (expected, column) in cases {
        assert_eq!(
            encode_block(std::slice::from_ref(&column)),
            hex(expected),
            "{} column",
            column.data_type.logical_type as i8
        );
    }
}

#[test]
fn the_null_bitmap_matches_the_reference_block() {
    // `c_null(int32)` with one NULL row: on a fresh process the reference
    // leaves the fixed slot zero and writes the bitmap of rows 1..=8191.
    let expected =
        hex("010000000301010000000000000000200000000f0000003b300000010000fe1f01000100fe1f");
    let mut column = flat(LogicalType::Integer, ColumnValues::Ints(vec![0]));
    column.nulls = vec![0];
    assert_eq!(encode_block(&[column]), expected);
}

#[test]
fn decodes_the_reference_block_bytes() {
    // The block portion (offset 51..101) of the captured reference
    // `Append` for `ix(id int, name varchar)` with one row `(7, "aa")`.
    let bytes = hex("02000000030101000000070000000020000001\
             09010100000002000061610000000000000000000000\
             000000000020000001");
    let (cols, used) = decode_block(&bytes).unwrap();
    assert_eq!(used, bytes.len());
    assert_eq!(cols.len(), 2);
    assert_eq!(cols[0].values, ColumnValues::Ints(vec![7]));
    assert_eq!(cols[1].values.varchar(0).as_deref(), Some("aa"));
}

#[test]
fn blocks_roundtrip_through_read_adv() {
    let cols = vec![
        flat(LogicalType::Integer, ColumnValues::Ints(vec![7])),
        flat(
            LogicalType::Varchar,
            ColumnValues::varchars(&[
                Some("aa"),
                Some("this string is definitely longer than thirteen bytes"),
            ]),
        ),
    ];
    let bytes = encode_block(&cols);
    let (decoded, used) = decode_block(&bytes).unwrap();
    assert_eq!(used, bytes.len());
    assert_eq!(decoded, cols);
}

#[test]
fn every_type_roundtrips_through_the_codec() {
    let cols = vec![
        flat(
            LogicalType::Boolean,
            ColumnValues::Bools(vec![true, false, true]),
        ),
        flat(LogicalType::TinyInt, ColumnValues::TinyInts(vec![-1, 2])),
        flat(LogicalType::SmallInt, ColumnValues::SmallInts(vec![-3, 4])),
        flat(LogicalType::Integer, ColumnValues::Ints(vec![-5, 6])),
        flat(LogicalType::BigInt, ColumnValues::I64(vec![-7, 8])),
        flat(LogicalType::Float, ColumnValues::F32(vec![-1.5, 2.25])),
        flat(LogicalType::Double, ColumnValues::F64(vec![-2.5, 3.125])),
        flat(
            LogicalType::Float16,
            ColumnValues::Half(vec![0x3e00, 0x4000]),
        ),
        flat(
            LogicalType::BFloat16,
            ColumnValues::Half(vec![0x4020, 0x4040]),
        ),
        flat(LogicalType::Date, ColumnValues::Ints(vec![1, 2])),
        flat(LogicalType::Time, ColumnValues::Ints(vec![3, 4])),
        flat(
            LogicalType::DateTime,
            ColumnValues::DateTimes(vec![(1, 2), (3, 4)]),
        ),
        flat(
            LogicalType::Timestamp,
            ColumnValues::DateTimes(vec![(5, 6), (7, 8)]),
        ),
        flat(
            LogicalType::Varchar,
            ColumnValues::varchars(&[Some("aa"), Some("a string longer than thirteen")]),
        ),
        flat(
            LogicalType::Json,
            ColumnValues::jsons(&[Some(&hex("0500000000")[..]), None]),
        ),
        BlockColumn::embedding(
            embedding_type(LogicalType::Embedding, EmbeddingDataType::Float, 2),
            1,
            hex("0000803f00000040"),
        ),
        BlockColumn::new(
            embedding_type(LogicalType::Tensor, EmbeddingDataType::Float, 2),
            ColumnValues::tensors(&[Some((1, hex("0000803f00000040")))]),
        ),
        BlockColumn::new(
            DataType {
                logical_type: LogicalType::Sparse,
                type_info: TypeInfo::Sparse {
                    data_type: EmbeddingDataType::Float,
                    index_type: EmbeddingDataType::Int32,
                    dimension: 8,
                    store_type: SparseStoreType::Sort,
                },
            },
            ColumnValues::sparses(&[Some((1, hex("01000000"), hex("0000003f")))]),
        ),
    ];
    let bytes = encode_block(&cols);
    let (decoded, used) = decode_block(&bytes).unwrap();
    assert_eq!(used, bytes.len());
    assert_eq!(decoded, cols);
}

#[test]
fn the_null_bitmap_roundtrips() {
    let mut column = flat(LogicalType::Integer, ColumnValues::Ints(vec![7, 8, 9]));
    column.nulls = vec![1];
    let bytes = encode_block(&[column.clone()]);
    let (decoded, _) = decode_block(&bytes).unwrap();
    assert_eq!(decoded[0].nulls, vec![1]);
    assert_eq!(decoded[0].values, column.values);
}

#[test]
fn port_block_roundtrips_through_the_reference_codec() {
    let mut block = DataBlock::new(
        vec![
            Column::new(PortLogicalType::Integer).unwrap(),
            Column::new(PortLogicalType::Varchar).unwrap(),
        ],
        2,
    );
    block.append_value(0, BlockValue::Int32(7)).unwrap();
    block.append_value(1, BlockValue::Str("aa".into())).unwrap();
    block.append_value(0, BlockValue::Int32(8)).unwrap();
    block.append_value(1, BlockValue::Str("bb".into())).unwrap();
    block.finalize();
    let cols = from_data_block(&block).unwrap();
    let bytes = encode_block(&cols);
    let (decoded, _) = decode_block(&bytes).unwrap();
    let back = to_data_block(&decoded).unwrap();
    assert_eq!(back.row_count(), 2);
    assert_eq!(back.get_value(0, 0), Some(BlockValue::Int32(7)));
    assert_eq!(back.get_value(1, 1), Some(BlockValue::Str("bb".into())));
}

#[cfg(test)]
mod f16_decode_tests {
    use common::fp16::f16_bits_to_f32 as f16_to_f32;

    /// The WAL decoder must agree with the column decoder on subnormals.
    ///
    /// `0x0001` is 2^-24; the old form shifted the mantissa into the f32
    /// exponent field and returned 0.
    #[test]
    fn wal_f16_subnormals_widen_correctly() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert!((f16_to_f32(0x0001) - 5.9604645e-8).abs() < 1e-15);
        assert_eq!(f16_to_f32(0x3c00), 1.0);
    }
}
