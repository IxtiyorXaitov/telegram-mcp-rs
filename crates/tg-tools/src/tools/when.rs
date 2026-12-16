//! Durations and points in time as tool arguments: `3600`, `"8h"`, `"1d12h"`, `"forever"`,
//! Unix timestamps and ISO-8601 dates.

use serde_json::Value;

/// Seconds in a day.
pub(crate) const DAY: i64 = 86_400;

/// The seconds a unit stands for: s, m, h, d, w, mo (31 days), y (365 days), with the usual
/// long forms.
fn unit_seconds(unit: &str) -> Option<i64> {
    Some(match unit {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
        "d" | "day" | "days" => DAY,
        "w" | "week" | "weeks" => 7 * DAY,
        "mo" | "month" | "months" => 31 * DAY,
        "y" | "year" | "years" => 365 * DAY,
        _ => return None,
    })
}

/// Parses a duration: whole seconds (`"90"`) or number-unit pairs (`"8h"`, `"1d 12h"`,
/// `"2 weeks"`). `None` when the text is not a duration.
pub(crate) fn parse_duration(text: &str) -> Option<i64> {
    let text = text.trim().to_ascii_lowercase();
    if text.is_empty() {
        return None;
    }
    let mut total: i64 = 0;
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits == 0 {
            return None;
        }
        let (number, tail) = rest.split_at(digits);
        let number: i64 = number.parse().ok()?;
        let tail = tail.trim_start();
        let unit_len = tail
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(unit_len);
        total = total.checked_add(number.checked_mul(unit_seconds(unit)?)?)?;
        rest = tail.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
    }
    Some(total)
}

/// Words that mean "no end".
fn is_forever(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "forever" | "never" | "always" | "permanent" | "permanently" | "off"
    )
}

/// A duration argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Span {
    /// No end (`"forever"`, `"never"`, `"off"`).
    Forever,
    /// That many seconds.
    Seconds(i64),
}

/// Reads a duration argument: a number of seconds or a duration string; `Ok(None)` for null.
///
/// # Errors
/// The message for a value that is not a duration (`name` is the argument).
pub(crate) fn span_arg(value: &Value, name: &str) -> Result<Option<Span>, String> {
    let bad = || {
        format!(
            "Error: {name} must be a number of seconds or a duration such as '30m', '8h', '2d', \
             '1w' or 'forever'."
        )
    };
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => n.as_i64().map(|s| Some(Span::Seconds(s))).ok_or_else(bad),
        Value::String(s) if is_forever(s) => Ok(Some(Span::Forever)),
        Value::String(s) => parse_duration(s)
            .map(|s| Some(Span::Seconds(s)))
            .ok_or_else(bad),
        _ => Err(bad()),
    }
}

/// The current Unix time.
pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A point in time argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum When {
    /// No end (`"never"`, `0`).
    Never,
    /// A Unix time.
    At(i64),
}

/// Reads a point in time: a Unix timestamp, an ISO-8601 date/time (UTC unless it carries an
/// offset), a duration from `now` (`"1d"`), or `"never"`/`0`; `Ok(None)` for null. A time that
/// is not after `now` is refused.
///
/// # Errors
/// The message for a value that cannot be read or lies in the past.
pub(crate) fn when_arg(value: &Value, now: i64, name: &str) -> Result<Option<When>, String> {
    let bad = || {
        format!(
            "Error: {name} must be a Unix timestamp, an ISO-8601 date/time (e.g. \
             '2026-05-01T14:30:00Z') or a duration from now such as '1h' or '7d'."
        )
    };
    let at = match value {
        Value::Null => return Ok(None),
        Value::Number(n) => match n.as_i64() {
            Some(0) => return Ok(Some(When::Never)),
            Some(ts) => ts,
            None => return Err(bad()),
        },
        Value::String(s) if is_forever(s) => return Ok(Some(When::Never)),
        Value::String(s) => {
            if let Some(span) = parse_duration(s) {
                now.checked_add(span).ok_or_else(bad)?
            } else {
                let (dt, _) = tg_core::time::parse_isoformat(&s.trim().replace('Z', "+00:00"))
                    .ok_or_else(bad)?;
                dt.msg_timestamp()
            }
        }
        _ => return Err(bad()),
    };
    if at <= now {
        return Err(format!(
            "Error: {name} must be in the future (got {}).",
            tg_core::time::isoformat_utc(at)
        ));
    }
    Ok(Some(When::At(at)))
}

/// A duration in words: `"1 week"`, `"2 days 3 hours"`, `"90 seconds"`.
pub(crate) fn describe_span(seconds: i64) -> String {
    let mut parts = Vec::new();
    let mut rest = seconds;
    for (unit, size) in [
        ("week", 7 * DAY),
        ("day", DAY),
        ("hour", 3_600),
        ("minute", 60),
    ] {
        let n = rest / size;
        if n > 0 {
            parts.push(format!("{n} {unit}{}", if n == 1 { "" } else { "s" }));
            rest -= n * size;
        }
    }
    if rest > 0 || parts.is_empty() {
        parts.push(format!("{rest} second{}", if rest == 1 { "" } else { "s" }));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Some(90));
        assert_eq!(parse_duration("30m"), Some(1_800));
        assert_eq!(parse_duration("8h"), Some(28_800));
        assert_eq!(parse_duration("1d 12h"), Some(129_600));
        assert_eq!(parse_duration("1D12H"), Some(129_600));
        assert_eq!(parse_duration("2 weeks"), Some(1_209_600));
        assert_eq!(parse_duration("1mo"), Some(2_678_400));
        assert_eq!(parse_duration("1y"), Some(31_536_000));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("h"), None);
        assert_eq!(parse_duration("3 fortnights"), None);
        assert_eq!(parse_duration("99999999999999999999d"), None);
    }

    #[test]
    fn spans() {
        assert_eq!(span_arg(&Value::Null, "x"), Ok(None));
        assert_eq!(span_arg(&json!(60), "x"), Ok(Some(Span::Seconds(60))));
        assert_eq!(
            span_arg(&json!("2d"), "x"),
            Ok(Some(Span::Seconds(172_800)))
        );
        assert_eq!(span_arg(&json!("Forever"), "x"), Ok(Some(Span::Forever)));
        let err = span_arg(&json!("soon"), "mute_for").unwrap_err();
        assert!(err.starts_with("Error: mute_for"), "{err}");
        assert!(span_arg(&json!(true), "x").is_err());
    }

    #[test]
    fn points_in_time() {
        let now = 1_700_000_000;
        assert_eq!(when_arg(&Value::Null, now, "x"), Ok(None));
        assert_eq!(when_arg(&json!(0), now, "x"), Ok(Some(When::Never)));
        assert_eq!(when_arg(&json!("never"), now, "x"), Ok(Some(When::Never)));
        assert_eq!(
            when_arg(&json!(now + 5), now, "x"),
            Ok(Some(When::At(now + 5)))
        );
        assert_eq!(
            when_arg(&json!("1h"), now, "x"),
            Ok(Some(When::At(now + 3_600)))
        );
        assert_eq!(
            when_arg(&json!("2030-01-01T00:00:00Z"), now, "x"),
            Ok(Some(When::At(1_893_456_000)))
        );
        assert_eq!(
            when_arg(&json!("2030-01-01"), now, "x"),
            Ok(Some(When::At(1_893_456_000)))
        );
        let past = when_arg(&json!(now - 1), now, "expire_date").unwrap_err();
        assert!(past.contains("must be in the future"), "{past}");
        assert!(when_arg(&json!("whenever"), now, "x").is_err());
    }

    #[test]
    fn spans_in_words() {
        assert_eq!(describe_span(604_800), "1 week");
        assert_eq!(describe_span(97_200), "1 day 3 hours");
        assert_eq!(describe_span(90), "1 minute 30 seconds");
        assert_eq!(describe_span(0), "0 seconds");
    }
}
