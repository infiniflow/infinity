use super::*;

fn table() -> TableDef {
    TableDef {
        schema_name: "default_db".into(),
        table_name: "wdldl".into(),
        table_comment: String::new(),
        columns: vec![
            ColumnDef {
                id: 0,
                column_type: DataType::new(LogicalType::Integer),
                name: "id".into(),
                constraints: vec![],
                comment: String::new(),
                default_expr: ConstantExpr::Null,
                build_bloom_filter: false,
            },
            ColumnDef {
                id: 1,
                column_type: DataType::new(LogicalType::Varchar),
                name: "name".into(),
                constraints: vec![],
                comment: String::new(),
                default_expr: ConstantExpr::Null,
                build_bloom_filter: false,
            },
            ColumnDef {
                id: 2,
                column_type: DataType {
                    logical_type: LogicalType::Embedding,
                    type_info: TypeInfo::Embedding {
                        element_type: EmbeddingDataType::Float,
                        dimension: 4,
                    },
                },
                name: "v".into(),
                constraints: vec![],
                comment: String::new(),
                default_expr: ConstantExpr::Null,
                build_bloom_filter: false,
            },
            ColumnDef {
                id: 3,
                column_type: DataType {
                    logical_type: LogicalType::Sparse,
                    type_info: TypeInfo::Sparse {
                        data_type: EmbeddingDataType::Float,
                        index_type: EmbeddingDataType::Int32,
                        dimension: 8,
                        store_type: SparseStoreType::Sort,
                    },
                },
                name: "s".into(),
                constraints: vec![],
                comment: String::new(),
                default_expr: ConstantExpr::Null,
                build_bloom_filter: false,
            },
        ],
    }
}

#[test]
fn roundtrips_every_column_type() {
    let t = table();
    let mut bytes = Vec::new();
    t.write_adv(&mut bytes);
    let mut r = Reader::new(&bytes);
    assert_eq!(TableDef::read_adv(&mut r).unwrap(), t);
}

#[test]
fn header_prefix_matches_the_captured_reference() {
    // `db_name/db_id/table_id` are written by `WalCmdCreateTableV2` before
    // the `TableDef`; the TableDef itself starts with the schema name.
    let t = table();
    let mut bytes = Vec::new();
    t.write_adv(&mut bytes);
    // schema "default_db" -> 0a000000 64656661756c745f6462
    assert_eq!(&bytes[..14], &hex("0a00000064656661756c745f6462")[..]);
    // then "wdldl" -> 050000 00 77646c646c
    assert_eq!(&bytes[14..23], &hex("0500000077646c646c")[..]);
    // empty table comment + 4 columns
    assert_eq!(&bytes[23..31], &hex("0000000004000000")[..]);
}

#[test]
fn whole_table_def_matches_the_reference_bytes() {
    // Captured from the reference's `WalCmdCreateTableV2`
    // (`wal.log`, CREATE TABLE wdldl(id int, name varchar,
    //  v vector,4,float, s sparse,8,float,int)). The command payload is
    // [db_name][db_id][table_id][TableDef]; this decodes the TableDef with
    // our reader and re-encodes it, asserting the exact bytes back.
    let payload = hex(
        "0a00000064656661756c745f6462010000003101000000300a00000064656661756c745f6462\
             0500000077646c646c000000000400000000000000000000000302000000696400000000000000000\
             400000000010000000000000009040000006e616d6500000000000000000400000000020000000000\
             000017050400000001000000760000000000000000040000000003000000000000001e0503080000\
             000000000000010000007300000000000000000400000000",
    );
    let mut r = Reader::new(&payload);
    let _db = r.string().unwrap();
    let _db_id = r.string().unwrap();
    let _table_id = r.string().unwrap();
    let tstart = r.pos;
    let td = TableDef::read_adv(&mut r).unwrap();
    let consumed = &payload[tstart..r.pos];
    let mut re = Vec::new();
    td.write_adv(&mut re);
    assert_eq!(re, consumed, "the TableDef bytes differ from the reference");

    // Sanity: the decoded table matches what the schema says.
    assert_eq!(td.table_name, "wdldl");
    let names: Vec<_> = td.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["id", "name", "v", "s"]);
    assert_eq!(td.columns[0].column_type.logical_type, LogicalType::Integer);
    assert_eq!(td.columns[1].column_type.logical_type, LogicalType::Varchar);
    assert_eq!(
        td.columns[2].column_type.logical_type,
        LogicalType::Embedding
    );
    assert_eq!(td.columns[3].column_type.logical_type, LogicalType::Sparse);
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}
