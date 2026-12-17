//! Printing and parsing ISO 8601 dates.
//!
//! [`DateTime::isoformat`] drops the fraction when the microseconds are zero and writes UTC as
//! `+00:00`, never `Z`. [`parse_isoformat`] accepts a wide set of ISO 8601 forms (basic and
//! extended dates, ISO week dates, any single separator character, fractions after `.` or
//! `,`, and offsets with seconds and microseconds), so loosely written `schedule_date` values
//! are still accepted.

use std::fmt::Write as _;

/// Seconds from 1970-01-01 to 0001-01-01.
const MIN_UNIX: i64 = -62_135_596_800;
/// Seconds from 1970-01-01 to 9999-12-31T23:59:59.
const MAX_UNIX: i64 = 253_402_300_799;

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The proleptic Gregorian date of a day count since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// An aware datetime: a UTC instant plus the fixed offset it is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DateTime {
    /// Whole seconds since the Unix epoch (UTC), floored.
    pub unix: i64,
    /// Microseconds within the second, `0..1_000_000`.
    pub micros: u32,
    /// UTC offset in microseconds (strictly between -24h and +24h).
    pub offset_micros: i64,
}

impl DateTime {
    /// A UTC datetime.
    #[must_use]
    pub fn utc(unix: i64, micros: u32) -> Self {
        Self {
            unix,
            micros,
            offset_micros: 0,
        }
    }

    /// The UTC date of a Unix timestamp; `None` outside years 1..=9999.
    #[must_use]
    pub fn from_timestamp(ts: i128) -> Option<Self> {
        let ts = i64::try_from(ts).ok()?;
        (MIN_UNIX..=MAX_UNIX)
            .contains(&ts)
            .then(|| Self::utc(ts, 0))
    }

    /// Microseconds since the epoch.
    #[must_use]
    pub fn unix_micros(&self) -> i128 {
        i128::from(self.unix) * 1_000_000 + i128::from(self.micros)
    }

    /// The TL `int` date for this instant: whole seconds, truncated toward zero.
    #[must_use]
    pub fn msg_timestamp(&self) -> i64 {
        if self.unix < 0 && self.micros > 0 {
            self.unix + 1
        } else {
            self.unix
        }
    }

    /// `YYYY-MM-DDTHH:MM:SS`, then `.ffffff` when the microseconds are non-zero, then the
    /// offset as `+HH:MM` (with seconds and microseconds when non-zero).
    #[must_use]
    pub fn isoformat(&self) -> String {
        let local = self.unix_micros() + i128::from(self.offset_micros);
        let secs = i64::try_from(local.div_euclid(1_000_000)).unwrap_or(0);
        let micros = local.rem_euclid(1_000_000);
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        let (y, m, d) = civil_from_days(days);
        let mut out = format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
            sod / 3600,
            (sod % 3600) / 60,
            sod % 60
        );
        if micros != 0 {
            let _ = write!(out, ".{micros:06}");
        }
        out.push_str(&format_offset(self.offset_micros));
        out
    }
}

/// Renders a UTC offset: `+HH:MM`, plus `:SS` and `.ffffff` when non-zero.
fn format_offset(offset_micros: i64) -> String {
    let sign = if offset_micros < 0 { '-' } else { '+' };
    let total = offset_micros.unsigned_abs();
    let micros = total % 1_000_000;
    let secs = total / 1_000_000;
    let mut out = format!("{sign}{:02}:{:02}", secs / 3600, (secs % 3600) / 60);
    if !secs.is_multiple_of(60) || micros != 0 {
        let _ = write!(out, ":{:02}", secs % 60);
        if micros != 0 {
            let _ = write!(out, ".{micros:06}");
        }
    }
    out
}

/// [`DateTime::isoformat`] of a UTC timestamp, as for Telegram dates.
#[must_use]
pub fn isoformat_utc(unix: i64) -> String {
    DateTime::utc(unix, 0).isoformat()
}

/// Reads `n` ASCII digits.
fn digits(s: &[u8], pos: usize, n: usize) -> Option<i64> {
    let part = s.get(pos..pos + n)?;
    let mut v = 0i64;
    for &b in part {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + i64::from(b - b'0');
    }
    Some(v)
}

/// Index of the date/time separator in an ISO 8601 string (ASCII bytes): after `YYYY-MM-DD`
/// or `YYYY-Www[-D]` in extended form, after `YYYYMMDD` or `YYYYWww[D]` in basic form.
fn separator_location(s: &[u8]) -> Option<usize> {
    let len = s.len();
    if len == 7 {
        return Some(7);
    }
    let at = |i: usize| s.get(i).copied();
    let is_digit = |i: usize| at(i).is_some_and(|b| b.is_ascii_digit());
    if at(4) == Some(b'-') {
        if at(5) == Some(b'W') {
            if len > 8 && at(8) == Some(b'-') {
                if len == 9 {
                    return None;
                }
                if len > 10 && is_digit(10) {
                    return Some(8);
                }
                return Some(10);
            }
            return Some(8);
        }
        return Some(10);
    }
    if at(4) == Some(b'W') {
        let mut idx = 7;
        while idx < len && is_digit(idx) {
            idx += 1;
        }
        if idx < 9 {
            return Some(idx);
        }
        return Some(if idx % 2 == 0 { 7 } else { 8 });
    }
    Some(8)
}

/// The Monday of ISO week 1, as days since 1970-01-01.
fn iso_week1_monday(year: i64) -> i64 {
    let jan1 = days_from_civil(year, 1, 1);
    // 1970-01-01 was a Thursday; weekday() with Monday = 0.
    let weekday = (jan1 + 3).rem_euclid(7);
    let monday = jan1 - weekday;
    if weekday > 3 { monday + 7 } else { monday }
}

fn iso_to_days(year: i64, week: i64, day: i64) -> Option<i64> {
    if !(1..=9999).contains(&year) {
        return None;
    }
    if !(1..53).contains(&week) {
        let jan1 = days_from_civil(year, 1, 1);
        // Weekday of January 1st: 0 = Sunday ... 4 = Thursday.
        let first_weekday = (jan1 + 4).rem_euclid(7);
        let long_year = first_weekday == 4 || (first_weekday == 3 && is_leap(year));
        if week != 53 || !long_year {
            return None;
        }
    }
    if !(1..8).contains(&day) {
        return None;
    }
    Some(iso_week1_monday(year) + (week - 1) * 7 + (day - 1))
}

/// Returns days since the epoch for the date part.
fn parse_date(s: &[u8]) -> Option<i64> {
    let year = digits(s, 0, 4)?;
    let len = s.len();
    let sep = s.get(4) == Some(&b'-');
    let mut pos = 4 + usize::from(sep);
    if s.get(pos) == Some(&b'W') {
        pos += 1;
        let week = digits(s, pos, 2)?;
        pos += 2;
        let day = if pos < len {
            if sep {
                if s.get(pos) != Some(&b'-') {
                    return None;
                }
                pos += 1;
            }
            digits(s, pos, 1)?
        } else {
            1
        };
        let days = iso_to_days(year, week, day)?;
        let (y, _, _) = civil_from_days(days);
        return (1..=9999).contains(&y).then_some(days);
    }
    let month = digits(s, pos, 2)?;
    pos += 2;
    if sep {
        if s.get(pos) != Some(&b'-') {
            return None;
        }
        pos += 1;
    }
    let day = digits(s, pos, 2)?;
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

/// Parses `HH[:MM[:SS[.ffffff]]]` (or the same without colons) in `s[start..end]`. Returns
/// `(h, m, s, us, rest_is_end)`; `rest_is_end` is false when characters remain after the
/// parsed part.
fn parse_hms(s: &[u8], start: usize, end: usize) -> Option<([i64; 4], bool)> {
    let mut vals = [0i64; 4];
    let mut pos = start;
    let mut has_sep = true;
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    for (i, slot) in vals.iter_mut().take(3).enumerate() {
        *slot = digits(s, pos, 2)?;
        pos += 2;
        let c = at(pos);
        pos += 1;
        if i == 0 {
            has_sep = c == b':';
        }
        if pos >= end {
            return Some((vals, c == 0));
        }
        if c == b'.' || c == b',' {
            break;
        }
        if !(has_sep && c == b':') {
            if has_sep {
                return None;
            }
            pos -= 1;
        }
    }
    // A time that did not stop at `.`/`,` also falls through to here and reads whatever
    // digits follow as the fraction.
    let remaining = end.saturating_sub(pos);
    let to_parse = remaining.min(6);
    if to_parse == 0 {
        return None;
    }
    let mut us = digits(s, pos, to_parse)?;
    for _ in to_parse..6 {
        us *= 10;
    }
    vals[3] = us;
    pos += to_parse;
    while at(pos).is_ascii_digit() {
        pos += 1;
    }
    Some((vals, at(pos) == 0))
}

/// Returns `(seconds of day, micros, offset micros or None)`.
fn parse_time(s: &[u8]) -> Option<(i64, i64, Option<i64>)> {
    let len = s.len();
    let tz = s
        .iter()
        .position(|&b| matches!(b, b'Z' | b'+' | b'-'))
        .unwrap_or(len);
    let (t, rest_is_end) = parse_hms(s, 0, tz)?;
    let offset = if tz == len {
        if !rest_is_end {
            return None;
        }
        None
    } else if s.get(tz) == Some(&b'Z') {
        if tz + 1 != len {
            return None;
        }
        Some(0)
    } else {
        let sign = if s.get(tz) == Some(&b'-') { -1 } else { 1 };
        let (o, end) = parse_hms(s, tz + 1, len)?;
        if !end {
            return None;
        }
        let micros = ((o[0] * 3600 + o[1] * 60 + o[2]) * 1_000_000 + o[3]) * sign;
        if micros.abs() >= 86_400 * 1_000_000 {
            return None;
        }
        Some(micros)
    };
    let [h, m, sec, us] = t;
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    Some((h * 3600 + m * 60 + sec, us, offset))
}

/// Parses an ISO 8601 date or date-time. The bool is whether the text carried an offset;
/// naive results get offset zero and `unix` computed as if they were UTC.
#[must_use]
pub fn parse_isoformat(input: &str) -> Option<(DateTime, bool)> {
    let chars: Vec<char> = input.chars().collect();
    if chars.len() < 7 {
        return None;
    }
    // Only the date/time separator may be non-ASCII; it is skipped as one character. Other
    // non-ASCII characters are mapped to a byte that no rule accepts.
    let probe: Vec<u8> = chars
        .iter()
        .map(|&c| if c.is_ascii() { c as u8 } else { 0xFF })
        .collect();
    let sep = separator_location(&probe)?;
    let date_part = probe.get(..sep)?;
    if date_part.contains(&0xFF) {
        return None;
    }
    let days = parse_date(date_part)?;
    let (sod, micros, offset) = if chars.len() > sep {
        let time: Vec<u8> = probe.get(sep + 1..)?.to_vec();
        if time.contains(&0xFF) {
            return None;
        }
        parse_time(&time)?
    } else {
        (0, 0, None)
    };
    let local = days * 86_400 + sod;
    let offset_micros = offset.unwrap_or(0);
    let utc_micros = i128::from(local) * 1_000_000 + i128::from(micros) - i128::from(offset_micros);
    let unix = i64::try_from(utc_micros.div_euclid(1_000_000)).ok()?;
    let micros = u32::try_from(utc_micros.rem_euclid(1_000_000)).ok()?;
    Some((
        DateTime {
            unix,
            micros,
            offset_micros,
        },
        offset.is_some(),
    ))
}

/// A `schedule_date` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleDate<'a> {
    /// A Unix timestamp (JSON integer; `true`/`false` count as 1/0).
    Timestamp(i128),
    /// Any other value, converted to text by the caller.
    Text(&'a str),
}

/// Parses a `schedule_date` argument and checks it is later than `now`. Every `Z` in text is
/// replaced by `+00:00` before parsing.
///
/// # Errors
/// The message clients see for unparseable input, or for a date that is not in the future.
pub fn parse_schedule_date(value: &ScheduleDate<'_>, now: DateTime) -> Result<DateTime, String> {
    let parsed = match value {
        ScheduleDate::Timestamp(ts) => DateTime::from_timestamp(*ts),
        ScheduleDate::Text(text) => {
            parse_isoformat(&text.replace('Z', "+00:00")).map(|(dt, _aware)| dt)
        }
    };
    let Some(dt) = parsed else {
        return Err(
            "Error: schedule_date could not be parsed. Use an ISO-8601 date/time or Unix \
             timestamp."
                .to_owned(),
        );
    };
    if dt.unix_micros() <= now.unix_micros() {
        return Err(format!(
            "Error: schedule_date must be in the future (got {}, now {}).",
            dt.isoformat(),
            now.isoformat()
        ));
    }
    if dt.msg_timestamp() > TL_DATE_MAX {
        return Err(too_late("schedule_date", &dt));
    }
    Ok(dt)
}

/// The latest moment a Telegram date (a signed 32-bit number of seconds) can hold.
pub const TL_DATE_MAX: i64 = 2_147_483_647;

/// The refusal for a date past [`TL_DATE_MAX`].
#[must_use]
pub fn too_late(name: &str, dt: &DateTime) -> String {
    format!(
        "Error: {name} is too far in the future (got {}). Telegram accepts dates up to {}.",
        dt.isoformat(),
        isoformat_utc(TL_DATE_MAX)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for days in [-719_162, -1, 0, 1, 10_957, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(1, 1, 1) * 86_400, MIN_UNIX);
    }

    #[test]
    fn isoformat_output() {
        assert_eq!(isoformat_utc(1_714_953_600), "2024-05-06T00:00:00+00:00");
        let dt = DateTime {
            unix: 0,
            micros: 5,
            offset_micros: -(5 * 3600 + 30 * 60) * 1_000_000 - 500_000,
        };
        assert_eq!(dt.isoformat(), "1969-12-31T18:29:59.500005-05:30:00.500000");
        assert_eq!(
            DateTime::from_timestamp(MIN_UNIX.into())
                .unwrap()
                .isoformat(),
            "0001-01-01T00:00:00+00:00"
        );
        assert_eq!(DateTime::from_timestamp((MIN_UNIX - 1).into()), None);
        assert_eq!(DateTime::from_timestamp((MAX_UNIX + 1).into()), None);
        assert_eq!(DateTime::utc(-1, 500_000).msg_timestamp(), 0);
        assert_eq!(DateTime::utc(5, 500_000).msg_timestamp(), 5);
    }

    #[test]
    fn schedule() {
        let now = DateTime::utc(1_800_000_000, 123_456);
        let future = parse_schedule_date(&ScheduleDate::Timestamp(1_900_000_000), now).unwrap();
        assert_eq!(future.unix, 1_900_000_000);
        assert_eq!(
            parse_schedule_date(&ScheduleDate::Timestamp(1), now).unwrap_err(),
            "Error: schedule_date must be in the future (got 1970-01-01T00:00:01+00:00, now \
             2027-01-15T08:00:00.123456+00:00)."
        );
        assert_eq!(
            parse_schedule_date(&ScheduleDate::Text("nope"), now).unwrap_err(),
            "Error: schedule_date could not be parsed. Use an ISO-8601 date/time or Unix \
             timestamp."
        );
        assert_eq!(
            parse_schedule_date(&ScheduleDate::Timestamp(i128::from(TL_DATE_MAX) + 1), now)
                .unwrap_err(),
            "Error: schedule_date is too far in the future (got 2038-01-19T03:14:08+00:00). \
             Telegram accepts dates up to 2038-01-19T03:14:07+00:00."
        );
        assert!(
            parse_schedule_date(&ScheduleDate::Timestamp(i128::from(TL_DATE_MAX)), now).is_ok()
        );
        let z = parse_schedule_date(&ScheduleDate::Text("2030-01-02T03:04:05Z"), now).unwrap();
        assert_eq!(z.isoformat(), "2030-01-02T03:04:05+00:00");
        let off =
            parse_schedule_date(&ScheduleDate::Text("2030-01-02T03:04:05+05:30"), now).unwrap();
        assert_eq!(off.isoformat(), "2030-01-02T03:04:05+05:30");
        assert_eq!(off.unix, z.unix - 19_800);
    }
}
