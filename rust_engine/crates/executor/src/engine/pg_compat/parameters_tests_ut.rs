use super::*;

#[test]
fn postgres_bind_preserves_text_and_separates_null() {
    let text = b"a'; SELECT 1; --";
    let values = decode_parameters(
        &[Type::Text, Type::Text, Type::Text, Type::Int4],
        &[Format::Text, Format::Text, Format::Binary, Format::Binary],
        &[
            Some(text),
            Some(b"null"),
            None,
            Some(&i32::MIN.to_be_bytes()),
        ],
    )
    .unwrap();
    assert_eq!(
        values,
        [
            Value::Str(String::from_utf8_lossy(text).into_owned()),
            Value::Str("null".into()),
            Value::Null,
            Value::Int(i64::from(i32::MIN))
        ]
    );
}

#[test]
fn postgres_bind_rejects_invalid_counts_and_values() {
    assert_eq!(
        decode_parameters(&[Type::Int4], &[], &[]),
        Err(BindError::Count)
    );
    assert_eq!(
        decode_parameters(
            &[Type::Int4],
            &[Format::Text, Format::Binary],
            &[Some(b"5")]
        ),
        Err(BindError::FormatCount)
    );
    assert_eq!(
        decode_parameters(&[Type::Int2], &[], &[Some(b"32768")]),
        Err(BindError::InvalidText)
    );
    assert_eq!(
        decode_parameters(&[Type::Int4], &[Format::Binary], &[Some(&[0, 1])]),
        Err(BindError::InvalidBinary)
    );
    assert_eq!(
        decode_parameters(&[Type::Text], &[Format::Binary], &[Some(b"\0")]),
        Err(BindError::InvalidBinary)
    );
}

#[test]
fn postgres_bind_decodes_tuple_and_transaction_ids() {
    let tid = super::super::TupleId {
        block: 1025,
        offset: 8192,
    };
    let xid = u32::MAX - 1;
    let expected = [Value::Int(tid.packed()), Value::Int(i64::from(xid))];
    assert_eq!(
        decode_parameters(
            &[Type::Tid, Type::Xid],
            &[Format::Binary],
            &[Some(&tid.to_binary()), Some(&xid.to_be_bytes())]
        )
        .unwrap(),
        expected
    );
    assert_eq!(
        decode_parameters(
            &[Type::Tid, Type::Xid],
            &[Format::Text],
            &[Some(b"(1025,8192)"), Some(b"4294967294")]
        )
        .unwrap(),
        expected
    );
    assert_eq!(
        decode_text(Type::Tid, b"(1,65536)"),
        Err(BindError::InvalidText)
    );
    assert_eq!(
        decode_text(Type::Xid, b"4294967296"),
        Err(BindError::InvalidText)
    );
}

#[test]
fn array_bind_preserves_bounds_and_rejects_malformed_payloads() {
    let text = br#"[-2:1]={"",NULL,"null",trail\ }"#;
    assert_eq!(
        decode_text(Type::TextArray, text).unwrap(),
        Value::Str(r#"[-2:1]={"",NULL,"null","trail "}"#.into())
    );
    for malformed in [b"[1:3]={a,b}".as_slice(), b"{a,}", b"{{a}}", b"{a,,b}"] {
        assert_eq!(
            decode_text(Type::TextArray, malformed),
            Err(BindError::InvalidText)
        );
    }
    let valid = [1_i32, 1, 23, 2, -3, 4, 9, -1]
        .map(i32::to_be_bytes)
        .concat();
    assert_eq!(
        decode_binary(Type::Int4Array, &valid).unwrap(),
        Value::Str("[-3:-2]={9,NULL}".into())
    );
    for (offset, replacement) in [(0, 2_i32), (4, 0), (8, 25), (12, i32::MAX), (20, 5)] {
        let mut malformed = valid.clone();
        malformed[offset..offset + 4].copy_from_slice(&replacement.to_be_bytes());
        assert_eq!(
            decode_binary(Type::Int4Array, &malformed),
            Err(BindError::InvalidBinary)
        );
    }
    assert_eq!(
        decode_binary(Type::Int4Array, &valid[..valid.len() - 1]),
        Err(BindError::InvalidBinary)
    );
}
