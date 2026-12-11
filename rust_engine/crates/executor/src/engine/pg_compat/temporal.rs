// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use storage::{date_to_days, days_to_date, secs_to_time};

use super::{QueryError, Type};

const PG_EPOCH: i32 = 10_957;
const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;
const PG_EPOCH_JULIAN: i64 = 2_451_545;
const PG_DATE_END_JULIAN: i64 = 2_147_483_494;
const PG_TIMESTAMP_MIN: i64 = -211_813_488_000_000_000;
const PG_TIMESTAMP_END: i64 = 9_223_371_331_200_000_000;

pub fn temporal_binary(data_type: Type, text: &str) -> Result<Vec<u8>, QueryError> {
    let value = parse(data_type, text)
        .ok_or_else(|| QueryError::new("22007", "invalid PostgreSQL date or time"))?;
    Ok(if data_type == Type::Date {
        (value as i32).to_be_bytes().to_vec()
    } else {
        value.to_be_bytes().to_vec()
    })
}

pub(super) fn canonical_text(data_type: Type, text: &str) -> Option<String> {
    format(data_type, parse(data_type, text)?)
}

pub(super) fn cast_precision(
    data_type: Type,
    text: &str,
    precision: i32,
) -> Result<String, QueryError> {
    let value = parse(data_type, text)
        .ok_or_else(|| QueryError::new("22007", "invalid PostgreSQL date or time"))?;
    let rounded = if matches!(value, i64::MIN | i64::MAX) {
        value
    } else {
        let quantum = 10_i64.pow((6 - precision.clamp(0, 6)) as u32);
        let magnitude = value.unsigned_abs();
        let quantum = quantum as u64;
        let magnitude = ((magnitude + quantum / 2) / quantum) * quantum;
        i64::try_from(magnitude)
            .ok()
            .and_then(|magnitude| {
                if value < 0 {
                    magnitude.checked_neg()
                } else {
                    Some(magnitude)
                }
            })
            .ok_or_else(|| QueryError::new("22008", "PostgreSQL date or time is out of range"))?
    };
    format(data_type, rounded)
        .ok_or_else(|| QueryError::new("22008", "PostgreSQL date or time is out of range"))
}

pub(super) fn from_binary(data_type: Type, bytes: &[u8]) -> Option<String> {
    let value = if data_type == Type::Date {
        i64::from(i32::from_be_bytes(bytes.try_into().ok()?))
    } else {
        i64::from_be_bytes(bytes.try_into().ok()?)
    };
    format(data_type, value)
}

fn parse(data_type: Type, text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, infinite) = if data_type == Type::Date {
        (i64::from(i32::MIN), i64::from(i32::MAX))
    } else {
        (i64::MIN, i64::MAX)
    };
    if data_type != Type::Time {
        if text.eq_ignore_ascii_case("infinity") {
            return Some(infinite);
        }
        if text.eq_ignore_ascii_case("-infinity") {
            return Some(negative);
        }
    }
    let value = match data_type {
        Type::Date => parse_date(text).map(i64::from),
        Type::Time => parse_clock(text, false),
        Type::Timestamp | Type::TimestampTz => {
            let (text, before_common_era) = text
                .strip_suffix(" BC")
                .map_or((text, false), |text| (text, true));
            let (date, time) = text.split_once([' ', 'T']).unwrap_or((text, "00:00:00"));
            let days = civil_date(date, before_common_era)?;
            let time = parse_clock(time.trim(), data_type == Type::TimestampTz)?;
            i64::from(days)
                .checked_mul(MICROS_PER_DAY)?
                .checked_add(time)
                .filter(|value| !matches!(*value, i64::MIN | i64::MAX))
        }
        _ => None,
    }?;
    valid_finite(data_type, value).then_some(value)
}

fn valid_finite(data_type: Type, value: i64) -> bool {
    match data_type {
        Type::Date => (-PG_EPOCH_JULIAN..PG_DATE_END_JULIAN - PG_EPOCH_JULIAN).contains(&value),
        Type::Time => (0..=MICROS_PER_DAY).contains(&value),
        Type::Timestamp | Type::TimestampTz => {
            (PG_TIMESTAMP_MIN..PG_TIMESTAMP_END).contains(&value)
        }
        _ => false,
    }
}

fn parse_date(text: &str) -> Option<i32> {
    let (date, before_common_era) = text
        .strip_suffix(" BC")
        .map_or((text, false), |text| (text, true));
    civil_date(date, before_common_era)
}

fn civil_date(date: &str, before_common_era: bool) -> Option<i32> {
    let mut components = date.split(['-', '/']);
    let year = components.next()?.parse::<i32>().ok()?;
    let month = components.next()?.parse::<i32>().ok()?;
    let day = components.next()?.parse::<i32>().ok()?;
    if year < 1
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || components.next().is_some()
    {
        return None;
    }
    let year = if before_common_era { 1 - year } else { year };
    // Move BC years into a positive Gregorian cycle for the storage calendar.
    let cycle_year = year.rem_euclid(400) + 400;
    let iso = format!("{cycle_year:04}-{month:02}-{day:02}");
    let days = date_to_days(&iso)?;
    if days_to_date(days) != iso {
        return None;
    }
    i64::from(days)
        .checked_add((i64::from(year) - i64::from(cycle_year)) / 400 * 146_097)?
        .checked_sub(i64::from(PG_EPOCH))
        .and_then(|days| i32::try_from(days).ok())
        .filter(|days| !matches!(*days, i32::MIN | i32::MAX))
}

fn parse_clock(text: &str, use_timezone: bool) -> Option<i64> {
    let text = text.strip_suffix(['Z', 'z']).unwrap_or(text);
    let (clock, offset) = match text.find(['+', '-']) {
        Some(index) => {
            let offset = zone_offset(&text[index..])?;
            (&text[..index], if use_timezone { offset } else { 0 })
        }
        None => (text, 0),
    };
    let mut fields = clock.trim().split(':');
    let hours = fields.next()?.parse::<i64>().ok()?;
    let minutes = fields.next()?.parse::<i64>().ok()?;
    let seconds = fields.next().unwrap_or("0");
    if fields.next().is_some() {
        return None;
    }
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let seconds = seconds.parse::<i64>().ok()?;
    if !(0..=24).contains(&hours)
        || !(0..=59).contains(&minutes)
        || !(0..=59).contains(&seconds)
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    // PostgreSQL parses the fraction as a double before applying rint, so
    // that conversion can put a decimal tie just above or below the midpoint.
    let micros = if fraction.is_empty() {
        0
    } else {
        (format!("0.{fraction}").parse::<f64>().ok()? * MICROS_PER_SECOND as f64).round_ties_even()
            as i64
    };
    let clock = (hours * 3600 + minutes * 60 + seconds) * MICROS_PER_SECOND + micros;
    (clock <= MICROS_PER_DAY).then_some(clock - offset * MICROS_PER_SECOND)
}

fn zone_offset(text: &str) -> Option<i64> {
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let text = &text[1..];
    let mut fields = text.split(':');
    let first = fields.next()?;
    if !first.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = match (first.len(), fields.next()) {
        (4, None) => (&first[..2], &first[2..]),
        (_, minutes) => (first, minutes.unwrap_or("0")),
    };
    let (hours, minutes, seconds) = (
        hours.parse::<i64>().ok()?,
        minutes.parse::<i64>().ok()?,
        fields.next().unwrap_or("0").parse::<i64>().ok()?,
    );
    if fields.next().is_some()
        || !(0..=15).contains(&hours)
        || !(0..=59).contains(&minutes)
        || !(0..=59).contains(&seconds)
    {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60 + seconds))
}

fn format(data_type: Type, value: i64) -> Option<String> {
    match data_type {
        Type::Date if value == i64::from(i32::MIN) => Some("-infinity".into()),
        Type::Date if value == i64::from(i32::MAX) => Some("infinity".into()),
        Type::Date if valid_finite(data_type, value) => {
            let (date, suffix) = format_date(value)?;
            Some(date + suffix)
        }
        Type::Time => (0..=MICROS_PER_DAY)
            .contains(&value)
            .then(|| format_clock(value)),
        Type::Timestamp | Type::TimestampTz => match value {
            i64::MIN => Some("-infinity".into()),
            i64::MAX => Some("infinity".into()),
            _ if valid_finite(data_type, value) => {
                let (date, suffix) = format_date(value.div_euclid(MICROS_PER_DAY))?;
                let time = format_clock(value.rem_euclid(MICROS_PER_DAY));
                let zone = if data_type == Type::TimestampTz {
                    "+00"
                } else {
                    ""
                };
                Some(format!("{date} {time}{zone}{suffix}"))
            }
            _ => None,
        },
        _ => None,
    }
}

fn format_date(days: i64) -> Option<(String, &'static str)> {
    let date = days_to_date(i32::try_from(days.checked_add(i64::from(PG_EPOCH))?).ok()?);
    let (year_month, day) = date.rsplit_once('-')?;
    let (year, month) = year_month.rsplit_once('-')?;
    let year = year.parse::<i32>().ok()?;
    Some(if year < 1 {
        (format!("{:04}-{month}-{day}", 1 - year), " BC")
    } else {
        (date, "")
    })
}

fn format_clock(value: i64) -> String {
    if value == MICROS_PER_DAY {
        return "24:00:00".to_owned();
    }
    let mut clock = secs_to_time((value / MICROS_PER_SECOND) as i32);
    let micros = value % MICROS_PER_SECOND;
    if micros != 0 {
        let fraction = format!("{micros:06}");
        clock.push('.');
        clock.push_str(fraction.trim_end_matches('0'));
    }
    clock
}

#[cfg(test)]
mod tests {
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
}
