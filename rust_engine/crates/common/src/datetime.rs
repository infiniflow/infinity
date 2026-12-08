// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Date/time kernels ported from the C++ parser types.
//!
//! C++: `src/parser/type/datetime/{date_type,interval_type}.cpp`.

use crate::types::{DateT, IntervalT, TimeUnit};
use crate::Error;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const DAYS_PER_YEAR_LEAP: i32 = 146097;
const EPOCH_YEAR: i32 = 1970;
const DAY_HOUR: i32 = 24;
const DAY_MINUTE: i32 = 24 * 60;
const DAY_SECOND: i32 = 24 * 60 * 60;

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// The reference `Config` default: `time_zone = "UTC"` with
/// `time_zone_bias = 8` (`config_ut.cpp:42-43`).
pub const DEFAULT_TIME_ZONE_BIAS_HOURS: i32 = 8;

/// `Config::hour_offset_`: the offset the current-time functions add to UTC.
///
/// The reference keeps it on its process-wide `Config`, read by
/// `CurrentDate`/`CurrentTime`/`CurrentTimestamp` through `InfinityContext`;
/// a process-wide value here is the same shape.
static TIME_ZONE_BIAS_HOURS: AtomicI32 = AtomicI32::new(DEFAULT_TIME_ZONE_BIAS_HOURS);

/// `Config::SetTimeZoneBias`: the offset, in whole hours.
pub fn set_time_zone_bias_hours(hours: i32) {
    TIME_ZONE_BIAS_HOURS.store(hours, Ordering::Relaxed);
}

/// The current offset, in hours.
pub fn time_zone_bias_hours() -> i32 {
    TIME_ZONE_BIAS_HOURS.load(Ordering::Relaxed)
}

/// `Config::ParseTimeZoneStr`'s `UTC±N` / `GMT±N` suffix as the bias, which is
/// the part `SET CONFIG time_zone` applies. Bare `"UTC"`/`"GMT"` is 0.
pub fn time_zone_bias_from_str(text: &str) -> Option<i32> {
    let lower = text.trim().to_ascii_lowercase();
    if lower == "utc" || lower == "gmt" {
        return Some(0);
    }
    let rest = lower
        .strip_prefix("utc")
        .or_else(|| lower.strip_prefix("gmt"))?;
    rest.trim().parse().ok()
}

/// `(date, time, timestamp)` text for the UTC instant `utc_secs`, shifted by
/// `bias_hours` and formatted as the reference prints them
/// (`DateType::ToString` for the date, `HH:MM:SS` for the time).
pub fn local_datetime_text(utc_secs: i64, bias_hours: i32) -> (String, String, String) {
    let local = utc_secs + i64::from(bias_hours) * 3_600;
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let date = DateT::new(days as i32).to_string_value();
    let time = format!(
        "{:02}:{:02}:{:02}",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    );
    let timestamp = format!("{date} {time}");
    (date, time, timestamp)
}

/// [`local_datetime_text`] for the current wall clock at the process bias.
pub fn local_now_text() -> (String, String, String) {
    let utc_secs = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    local_datetime_text(utc_secs, time_zone_bias_hours())
}

fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_date_valid(year: i32, month: i32, day: i32) -> bool {
    (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month)
}

/// Proleptic-Gregorian `(y, m, d)` -> days since 1970-01-01.
pub fn ymd_to_date(year: i32, month: i32, day: i32) -> Option<DateT> {
    if !is_date_valid(year, month, day) {
        return None;
    }
    let y = year as i64 - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719_468;
    Some(DateT::new(days as i32))
}

/// Days since 1970-01-01 -> proleptic-Gregorian `(y, m, d)`.
pub fn date_to_ymd(date: DateT) -> (i32, i32, i32) {
    let z = i64::from(date.value) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + i64::from(m <= 2)) as i32, m as i32, d as i32)
}

impl DateT {
    /// C++ `DateType::ConvertFromString` + `FromString`: `YYYY-MM-DD` or
    /// `YYYY/MM/DD`, with an optional leading `-` for negative years.
    pub fn from_string(&mut self, text: &str) -> crate::Result<()> {
        let bytes = text.as_bytes();
        let mut pos = 0usize;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }

        let negative_year = bytes.get(pos) == Some(&b'-');
        if negative_year {
            pos += 1;
        }

        let mut year: i32 = 0;
        let start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            year = year * 10 + i32::from(bytes[pos] - b'0');
            pos += 1;
            if year > 9999 {
                return Err(invalid_date());
            }
        }
        if pos == start {
            return Err(invalid_date());
        }
        if negative_year {
            year = -year;
        }
        if !matches!(bytes.get(pos), Some(b'-') | Some(b'/')) {
            return Err(invalid_date());
        }
        pos += 1;

        let mut month: i32 = 0;
        let start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            month = month * 10 + i32::from(bytes[pos] - b'0');
            pos += 1;
            if month > 12 {
                return Err(invalid_date());
            }
        }
        if pos == start {
            return Err(invalid_date());
        }
        if !matches!(bytes.get(pos), Some(b'-') | Some(b'/')) {
            return Err(invalid_date());
        }
        pos += 1;

        let mut day: i32 = 0;
        let start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            day = day * 10 + i32::from(bytes[pos] - b'0');
            pos += 1;
        }
        if pos == start {
            return Err(invalid_date());
        }
        // The C++ parser stops at the first non-digit and ignores the rest.
        let _ = pos;

        match ymd_to_date(year, month, day) {
            Some(date) => {
                *self = date;
                Ok(())
            }
            None => Err(invalid_date()),
        }
    }

    /// C++ `DateType::ToString`.
    pub fn to_string_value(self) -> String {
        let (year, month, day) = date_to_ymd(self);
        format!("{year:04}-{month:02}-{day:02}")
    }

    /// C++ `DateType::Add`.
    #[allow(clippy::should_implement_trait)]
    pub fn add(self, interval: IntervalT) -> crate::Result<DateT> {
        let (year, month, day) = date_to_ymd(self);
        match interval.unit {
            TimeUnit::Year => {
                ymd_to_date(year + interval.value, month, day).ok_or_else(invalid_date)
            }
            TimeUnit::Month => {
                let mut year = year;
                let mut month = month + interval.value;
                if month > 12 {
                    year += (month - 1) / 12;
                    month = 1 + (month - 1) % 12;
                } else if month < 1 {
                    year += (month - 12) / 12;
                    month = 12 + (month - 12) % 12;
                }
                let day = day.min(days_in_month(year, month));
                ymd_to_date(year, month, day).ok_or_else(invalid_date)
            }
            TimeUnit::Day => Ok(DateT::new(self.value + interval.value)),
            TimeUnit::Hour => Ok(DateT::new(self.value + interval.value / DAY_HOUR)),
            TimeUnit::Minute => Ok(DateT::new(self.value + interval.value / DAY_MINUTE)),
            TimeUnit::Second => Ok(DateT::new(self.value + interval.value / DAY_SECOND)),
            TimeUnit::Invalid => Err(Error::Invalid("parser: Invalid interval unit.".into())),
        }
    }

    /// C++ `DateType::Subtract`.
    pub fn subtract(self, interval: IntervalT) -> crate::Result<DateT> {
        self.add(IntervalT::with_unit(-interval.value, interval.unit))
    }

    /// C++ `DateType::GetDatePart`.
    pub fn get_date_part(self, unit: TimeUnit) -> crate::Result<i64> {
        let (year, month, day) = date_to_ymd(self);
        match unit {
            TimeUnit::Year => Ok(i64::from(year)),
            TimeUnit::Month => Ok(i64::from(month)),
            TimeUnit::Day => Ok(i64::from(day)),
            TimeUnit::Hour => Err(Error::Invalid(
                "parser: Can't extract hour from date".into(),
            )),
            TimeUnit::Minute => Err(Error::Invalid(
                "parser: Can't extract minute from date".into(),
            )),
            TimeUnit::Second => Err(Error::Invalid(
                "parser: Can't extract second from date".into(),
            )),
            TimeUnit::Invalid => Err(Error::Invalid("parser: Invalid time unit".into())),
        }
    }
}

fn invalid_date() -> Error {
    Error::Invalid("parser: Invalid date format (YYYY-MM-DD or YYYY/MM/DD).".into())
}

// Silence the unused-constant warning while keeping the C++ constants visible.
const _: i32 = DAYS_PER_YEAR_LEAP + EPOCH_YEAR;

#[cfg(test)]
mod tests {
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
}
