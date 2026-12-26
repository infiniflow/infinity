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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// Howard Hinnant's `days_from_civil`: proleptic-Gregorian `(y, m, d)` to days since 1970-01-01.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to `(y, m, d)`.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Seconds since epoch to `(year, month, day, hour, minute, second)` in UTC.
pub fn utc_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let (year, m, d) = civil_from_days(days);
    (
        year,
        m as u32,
        d as u32,
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60,
    )
}

/// Proleptic-Gregorian `(y, m, d)` -> days since 1970-01-01.
pub fn ymd_to_date(year: i32, month: i32, day: i32) -> Option<DateT> {
    if !is_date_valid(year, month, day) {
        return None;
    }
    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    Some(DateT::new(days as i32))
}

/// Days since 1970-01-01 -> proleptic-Gregorian `(y, m, d)`.
pub fn date_to_ymd(date: DateT) -> (i32, i32, i32) {
    let (y, m, d) = civil_from_days(i64::from(date.value));
    (y as i32, m as i32, d as i32)
}
fn parse_date_part(
    bytes: &[u8],
    pos: &mut usize,
    max: i32,
    allow_negative: bool,
    require_separator: bool,
) -> crate::Result<i32> {
    let negative = allow_negative && bytes.get(*pos) == Some(&b'-');
    if negative {
        *pos += 1;
    }
    let mut value = 0i32;
    let start = *pos;
    while *pos < bytes.len() && bytes[*pos].is_ascii_digit() {
        value = value * 10 + i32::from(bytes[*pos] - b'0');
        *pos += 1;
        if value > max {
            return Err(invalid_date());
        }
    }
    if *pos == start {
        return Err(invalid_date());
    }
    if negative {
        value = -value;
    }
    if require_separator {
        if !matches!(bytes.get(*pos), Some(b'-') | Some(b'/')) {
            return Err(invalid_date());
        }
        *pos += 1;
    }
    Ok(value)
}

fn parse_date_year(bytes: &[u8], pos: &mut usize) -> crate::Result<i32> {
    parse_date_part(bytes, pos, 9999, true, true)
}

fn parse_date_month(bytes: &[u8], pos: &mut usize) -> crate::Result<i32> {
    parse_date_part(bytes, pos, 12, false, true)
}

fn parse_date_day(bytes: &[u8], pos: &mut usize) -> crate::Result<i32> {
    parse_date_part(bytes, pos, 31, false, false)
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
        let year = parse_date_year(bytes, &mut pos)?;
        let month = parse_date_month(bytes, &mut pos)?;
        let day = parse_date_day(bytes, &mut pos)?;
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
#[path = "datetime_tests_ut.rs"]
mod tests;

/// Renders a `SystemTime` in UTC as `YYYY-MM-DD HH:MM:SS.mmm.uuu` (with date)
/// or `HH:MM:SS:mmm:uuu:nnn`, matching the C++ profiler's timestamp columns.
pub fn format_system_time(ts: SystemTime, with_date: bool) -> String {
    let dur = ts.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let secs = dur.as_secs() as i64;
    let nanos = dur.subsec_nanos();
    let (year, month, day, hour, minute, second) = utc_civil(secs);
    let millis = nanos / 1_000_000;
    let micros = (nanos / 1_000) % 1_000;
    let sub_nanos = nanos % 1_000;
    if with_date {
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03}.{micros:03}")
    } else {
        format!("{hour:02}:{minute:02}:{second:02}:{millis:03}:{micros:03}:{sub_nanos:03}")
    }
}
