use super::*;

/// The offset moves the wall-clock text by whole hours; `secs` is a UTC
/// instant and each case is checked at the same instant.
#[test]
fn time_zone_bias_shifts_the_current_time_text() {
    // 2023-11-14T22:13:20Z.
    let utc = 1_700_000_000;
    assert_eq!(
        local_datetime_text(utc, 0),
        (
            "2023-11-14".to_string(),
            "22:13:20".to_string(),
            "2023-11-14 22:13:20".to_string()
        )
    );
    assert_eq!(
        local_datetime_text(utc, 8),
        (
            "2023-11-15".to_string(),
            "06:13:20".to_string(),
            "2023-11-15 06:13:20".to_string()
        )
    );
    assert_eq!(
        local_datetime_text(utc, -8),
        (
            "2023-11-14".to_string(),
            "14:13:20".to_string(),
            "2023-11-14 14:13:20".to_string()
        )
    );
    // The epoch itself, either side of the day boundary.
    assert_eq!(local_datetime_text(0, 8).2, "1970-01-01 08:00:00");
    assert_eq!(local_datetime_text(0, -8).2, "1969-12-31 16:00:00");
}

#[test]
fn time_zone_bias_parses_the_reference_spelling() {
    assert_eq!(time_zone_bias_from_str("UTC"), Some(0));
    assert_eq!(time_zone_bias_from_str("gmt"), Some(0));
    assert_eq!(time_zone_bias_from_str("UTC+8"), Some(8));
    assert_eq!(time_zone_bias_from_str(" utc -5 "), Some(-5));
    assert_eq!(time_zone_bias_from_str("Asia/Shanghai"), None);
}

// C++: src/unit_test/parser/type/datetime/date_type_ut.cpp:TestSameSize
#[test]
fn date_type_same_size() {
    assert_eq!(
        std::mem::size_of::<crate::DateTOld>(),
        std::mem::size_of::<DateT>()
    );
}

// C++: src/unit_test/parser/type/datetime/date_type_ut.cpp:TestFromString
#[test]
fn test_from_string() {
    let mut date = DateT::default();
    for good in [
        "2020-01-30",
        "4535-02-11",
        "2002-05-26",
        "-1587-8-1",
        "-4532/1/23",
        "2024/9/4",
        "2024-9/4",
        "2024/9-4",
    ] {
        assert!(date.from_string(good).is_ok(), "{good}");
    }
    for bad in [
        "2018/2/29",
        "20-1233/45",
        "-12354--56f1--ade",
        "1234@56.789",
        "qwlssmabz",
    ] {
        assert!(date.from_string(bad).is_err(), "{bad}");
    }
}

// C++: src/unit_test/parser/type/datetime/date_type_ut.cpp:TestAddSubstract
#[test]
fn test_add_subtract() {
    let mut date = DateT::default();
    date.from_string("2020-01-30").unwrap();
    assert_eq!(date.to_string_value(), "2020-01-30");

    let month = IntervalT::with_unit(1, TimeUnit::Month);
    assert_eq!(date.add(month).unwrap().to_string_value(), "2020-02-29");
    // Adding twice to the same input stays idempotent for month clamping.
    assert_eq!(date.add(month).unwrap().to_string_value(), "2020-02-29");

    let year = IntervalT::with_unit(1, TimeUnit::Year);
    assert_eq!(date.add(year).unwrap().to_string_value(), "2021-01-30");

    let months = IntervalT::with_unit(25, TimeUnit::Month);
    assert_eq!(date.add(months).unwrap().to_string_value(), "2022-02-28");

    let back = IntervalT::with_unit(23, TimeUnit::Month);
    assert_eq!(date.subtract(back).unwrap().to_string_value(), "2018-02-28");
}

// C++: src/unit_test/parser/type/datetime/date_type_ut.cpp:TestNegativeYears
#[test]
fn test_negative_years() {
    let mut date = DateT::default();
    date.from_string("-1/5/4").unwrap();
    assert_eq!(date.to_string_value(), "-001-05-04");
    assert_eq!(date.get_date_part(TimeUnit::Year).unwrap(), -1);
    assert_eq!(date.get_date_part(TimeUnit::Month).unwrap(), 5);
    assert_eq!(date.get_date_part(TimeUnit::Day).unwrap(), 4);

    let year = IntervalT::with_unit(3, TimeUnit::Year);
    let shifted = date.add(year).unwrap();
    assert_eq!(shifted.to_string_value(), "0002-05-04");
    assert_eq!(
        shifted.subtract(year).unwrap().to_string_value(),
        "-001-05-04"
    );
}

/// Howard Hinnant's `civil_from_days`: an implementation independent of
/// `DateT::to_string_value`, used as the std::chrono stand-in.
fn civil_from_days(z: i64) -> (i32, i32, i32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y } as i32, m as i32, d as i32)
}

fn ymd_text((y, m, d): (i32, i32, i32)) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

// C++: src/unit_test/parser/type/datetime/date_type_old_ut.cpp:test1
#[test]
fn date_type_old_test1() {
    let mut date = DateT::default();
    assert_eq!(date.to_string_value(), "1970-01-01");

    date.from_string("2000-01-01").unwrap();
    assert_eq!(date.to_string_value(), "2000-01-01");
    date.from_string("2000/10/31").unwrap();
    assert_eq!(date.to_string_value(), "2000-10-31");
    date.from_string("1-1-1").unwrap();
    assert_eq!(date.to_string_value(), "0001-01-01");
    date.from_string("9999-12-31").unwrap();
    assert_eq!(date.to_string_value(), "9999-12-31");

    assert!(date.from_string("0-0-0").is_err());
    assert!(date.from_string("0/0/0").is_err());
}

// C++: src/unit_test/parser/type/datetime/date_type_old_ut.cpp:TestEqStdChronoForward
#[test]
fn date_type_old_test_eq_std_chrono_forward() {
    let day = IntervalT::with_unit(1, TimeUnit::Day);
    let start = ymd_to_date(2020, 1, 31).unwrap();
    let mut date = start;
    for i in 0..30_000i64 {
        assert_eq!(
            date.to_string_value(),
            ymd_text(civil_from_days(i64::from(start.value) + i))
        );
        date = date.add(day).unwrap();
    }
}

// C++: src/unit_test/parser/type/datetime/date_type_old_ut.cpp:TestEqStdChronoBackward
#[test]
fn date_type_old_test_eq_std_chrono_backward() {
    let day = IntervalT::with_unit(1, TimeUnit::Day);
    let start = ymd_to_date(2020, 1, 31).unwrap();
    let mut date = start;
    for i in 0..30_000i64 {
        assert_eq!(
            date.to_string_value(),
            ymd_text(civil_from_days(i64::from(start.value) - i))
        );
        date = date.subtract(day).unwrap();
    }
}
