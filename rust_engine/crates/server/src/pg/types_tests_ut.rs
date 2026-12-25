use super::*;
use executor::Value;

#[test]
fn sends_binary_data_with_matching_description_and_null() {
    let columns = [
        ResultColumn::expression("number", Type::Int4, false),
        ResultColumn::expression("note", Type::Text, true),
    ];
    let formats = [Format::Binary];
    let description = row_description_frame(&columns, &formats).unwrap();
    assert_eq!(&description[20..24], &23_u32.to_be_bytes());
    assert_eq!(&description[30..32], &1_i16.to_be_bytes());
    let batch = Batch::from_rows(vec![vec![Value::Int(42), Value::Null]]);
    let data = data_row_frame(&batch, 0, &columns, &formats).unwrap();
    assert_eq!(&data[5..], b"\0\x02\0\0\0\x04\0\0\0\x2a\xff\xff\xff\xff");
}

#[test]
fn rejects_an_oversized_borrowed_field_in_either_format() {
    let columns = [ResultColumn::expression("large", Type::Text, false)];
    let batch = Batch::from_rows(vec![vec![Value::Str("a".repeat(MAX_SEND_FRAME))]]);
    for format in [Format::Text, Format::Binary] {
        let error = data_row_frame(&batch, 0, &columns, &[format]).unwrap_err();
        assert_eq!(error.code, "54000");
    }
}
