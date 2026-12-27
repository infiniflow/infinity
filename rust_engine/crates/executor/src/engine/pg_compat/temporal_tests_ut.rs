use super::*;

#[test]
fn validates_temporal_ranges_and_rounds_at_the_declared_precision() {
    assert!(canonical_text(Type::Time, "12:00:00+bogus").is_none());
    assert_eq!(
        canonical_text(Type::Time, "12:00:00+05").as_deref(),
        Some("12:00:00")
    );
    assert_eq!(
        canonical_text(Type::Time, "00:00:00.0000005").as_deref(),
        Some("00:00:00")
    );
    assert_eq!(
        canonical_text(Type::Time, "00:00:00.0000026").as_deref(),
        Some("00:00:00.000003")
    );
    assert_eq!(
        canonical_text(Type::Time, "00:00:00.0001255").as_deref(),
        Some("00:00:00.000125")
    );
    assert_eq!(
        canonical_text(Type::Time, "00:00:00.0001256").as_deref(),
        Some("00:00:00.000126")
    );
    assert!(canonical_text(Type::Date, "4714-01-01 BC").is_none());
    assert!(from_binary(Type::Timestamp, &(PG_TIMESTAMP_MIN - 1).to_be_bytes()).is_none());
    assert_eq!(
        cast_precision(Type::Time, "12:34:56.789", 0).unwrap(),
        "12:34:57"
    );
}

#[test]
fn dates_and_timestamps_use_the_postgres_epoch_and_preserve_precision() {
    for (kind, input, wire, canonical) in [
        (
            Type::Date,
            "1999-12-31",
            (-1_i32).to_be_bytes().to_vec(),
            "1999-12-31",
        ),
        (
            Type::Time,
            "00:00:00.000001",
            1_i64.to_be_bytes().to_vec(),
            "00:00:00.000001",
        ),
        (
            Type::Timestamp,
            "1999-12-31 23:59:59.999999",
            (-1_i64).to_be_bytes().to_vec(),
            "1999-12-31 23:59:59.999999",
        ),
        (
            Type::TimestampTz,
            "1999-12-31 19:00:00-05",
            0_i64.to_be_bytes().to_vec(),
            "2000-01-01 00:00:00+00",
        ),
    ] {
        assert_eq!(temporal_binary(kind, input).unwrap(), wire);
        assert_eq!(from_binary(kind, &wire).as_deref(), Some(canonical));
    }
    assert!(canonical_text(Type::Date, "2025-02-29").is_none());
    assert_eq!(
        canonical_text(Type::Time, "24:00").as_deref(),
        Some("24:00:00")
    );
    assert_eq!(
        canonical_text(Type::Date, "0001-01-01 BC").as_deref(),
        Some("0001-01-01 BC")
    );
    assert!(canonical_text(Type::TimestampTz, "2000-01-01 00:00:00+1€").is_none());
}
