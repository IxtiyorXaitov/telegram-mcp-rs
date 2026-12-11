//! String and number rules the tool outputs depend on.
//!
//! Whitespace trimming and splitting, integer and float parsing, and float formatting here
//! differ from the Rust standard library in small ways that show up in messages and in policy
//! decisions: whitespace is the full Unicode set, integers accept a sign, `_` separators and
//! digits of any script (so `"+7999"` is an ID and `"١٢"` is 12), and floats print in the
//! shortest round-trip form with a `.0` or exponent as described on each function.

use std::cmp::Ordering;
use std::fmt;
use std::fmt::Write as _;

use crate::unicode;

/// Whitespace: ASCII ` \t\n\v\f\r`, U+001C..U+001F, and every non-ASCII character of general
/// category `Zs` or bidi class `WS`, `B` or `S`.
#[must_use]
pub fn is_space(c: char) -> bool {
    if c.is_ascii() {
        matches!(c, ' ' | '\t'..='\r' | '\u{1c}'..='\u{1f}')
    } else {
        unicode::is_space(c)
    }
}

/// Trims [`is_space`] characters from both ends.
#[must_use]
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// Trims [`is_space`] characters from the start.
#[must_use]
pub fn lstrip(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

/// Trims [`is_space`] characters from the end.
#[must_use]
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// Splits on runs of [`is_space`] characters; empty parts are dropped.
pub fn split_whitespace(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_space).filter(|part| !part.is_empty())
}

/// Collapses every [`is_space`] run to one space and trims the ends.
#[must_use]
pub fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for part in split_whitespace(s) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// Full Unicode lowercase mapping; see [`unicode::lower`].
#[must_use]
pub fn lower(s: &str) -> String {
    unicode::lower(s)
}

/// Full Unicode uppercase mapping; see [`unicode::upper`].
#[must_use]
pub fn upper(s: &str) -> String {
    unicode::upper(s)
}

/// Full Unicode case folding; see [`unicode::casefold`].
#[must_use]
pub fn casefold(s: &str) -> String {
    unicode::casefold(s)
}

/// Non-empty and every character a digit (`Numeric_Type` `Digit` or `Decimal`, so `²` counts).
#[must_use]
pub fn is_digit_str(s: &str) -> bool {
    !s.is_empty() && s.chars().all(unicode::is_digit)
}

/// A decimal digit of any script (general category `Nd`).
#[must_use]
pub fn is_re_digit(c: char) -> bool {
    c.is_ascii_digit() || (!c.is_ascii() && unicode::decimal_value(c).is_some())
}

/// An optional `-` followed by one or more [`is_re_digit`] characters, nothing else.
#[must_use]
pub fn is_signed_re_digits(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    !digits.is_empty() && digits.chars().all(is_re_digit)
}

/// Integer strings with more digits than this are rejected by [`parse_int`].
pub const INT_MAX_STR_DIGITS: usize = 4300;

/// An integer of arbitrary size, compared by value.
///
/// Values that fit in `i64` (every real Telegram ID) are kept as such; anything larger keeps
/// its normalised decimal digits, so it can be printed and compared but never matches an ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WideInt {
    /// Fits in `i64`.
    Small(i64),
    /// Outside the `i64` range. `digits` has no leading zeros.
    Big {
        /// Sign.
        negative: bool,
        /// Decimal digits, most significant first.
        digits: String,
    },
}

impl WideInt {
    /// The value if it fits in `i64`.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Small(v) => Some(*v),
            Self::Big { .. } => None,
        }
    }

    /// Builds a value from a sign and normalised digits.
    fn from_digits(negative: bool, digits: &str) -> Self {
        let digits = digits.trim_start_matches('0');
        if digits.is_empty() {
            return Self::Small(0);
        }
        let parsed = if negative {
            format!("-{digits}").parse::<i64>().ok()
        } else {
            digits.parse::<i64>().ok()
        };
        match parsed {
            Some(v) => Self::Small(v),
            None => Self::Big {
                negative,
                digits: digits.to_owned(),
            },
        }
    }

    fn sign_and_magnitude(&self) -> (bool, String) {
        match self {
            Self::Small(v) => (*v < 0, v.unsigned_abs().to_string()),
            Self::Big { negative, digits } => (*negative, digits.clone()),
        }
    }
}

impl From<i64> for WideInt {
    fn from(v: i64) -> Self {
        Self::Small(v)
    }
}

impl fmt::Display for WideInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Small(v) => write!(f, "{v}"),
            Self::Big { negative, digits } => {
                if *negative {
                    f.write_str("-")?;
                }
                f.write_str(digits)
            }
        }
    }
}

impl Ord for WideInt {
    fn cmp(&self, other: &Self) -> Ordering {
        if let (Self::Small(a), Self::Small(b)) = (self, other) {
            return a.cmp(b);
        }
        let (an, ad) = self.sign_and_magnitude();
        let (bn, bd) = other.sign_and_magnitude();
        match (an, bn) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => ad.len().cmp(&bd.len()).then_with(|| ad.cmp(&bd)),
            (true, true) => bd.len().cmp(&ad.len()).then_with(|| bd.cmp(&ad)),
        }
    }
}

impl PartialOrd for WideInt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The whitespace [`parse_int`] and [`parse_float`] skip: ASCII ` \t\n\v\f\r`, plus every
/// non-ASCII whitespace character. Unlike [`is_space`], U+001C..U+001F are not skipped.
fn is_number_space(c: char) -> bool {
    if c.is_ascii() {
        matches!(c, ' ' | '\t'..='\r')
    } else {
        unicode::is_space(c)
    }
}

fn ascii_digit(c: char) -> Option<char> {
    if c.is_ascii_digit() {
        return Some(c);
    }
    if c.is_ascii() {
        return None;
    }
    unicode::decimal_value(c).and_then(|v| char::from_digit(v, 10))
}

/// Parses a base-10 integer. `None` when the text is not one.
///
/// Accepts surrounding whitespace, a `+`/`-` sign, single underscores between digits and
/// decimal digits of any script; more than [`INT_MAX_STR_DIGITS`] digits is rejected.
#[must_use]
pub fn parse_int(s: &str) -> Option<WideInt> {
    let body = s.trim_matches(is_number_space);
    let (negative, rest) = match body.chars().next()? {
        '-' => (true, body.get(1..)?),
        '+' => (false, body.get(1..)?),
        _ => (false, body),
    };
    let mut digits = String::with_capacity(rest.len());
    let mut prev_underscore = true; // also rejects a leading underscore
    for c in rest.chars() {
        if c == '_' {
            if prev_underscore {
                return None;
            }
            prev_underscore = true;
            continue;
        }
        digits.push(ascii_digit(c)?);
        prev_underscore = false;
    }
    if digits.is_empty() || prev_underscore || digits.len() > INT_MAX_STR_DIGITS {
        return None;
    }
    Some(WideInt::from_digits(negative, &digits))
}

/// Parses a float: surrounding whitespace, a sign, decimal or exponent notation, `inf`,
/// `infinity` and `nan` in any case, `_` between two digits, and decimal digits of any
/// script. `None` when the text is not one.
#[must_use]
pub fn parse_float(s: &str) -> Option<f64> {
    let body = s.trim_matches(is_number_space);
    if body.is_empty() {
        return None;
    }
    let mut ascii = String::with_capacity(body.len());
    let mut prev: Option<char> = None;
    let chars: Vec<char> = body.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            // Only between two digits.
            let before = prev.is_some_and(|p| p.is_ascii_digit());
            let after = chars.get(i + 1).copied().and_then(ascii_digit).is_some();
            if !before || !after {
                return None;
            }
            prev = Some('_');
            continue;
        }
        let mapped = if c.is_ascii() { c } else { ascii_digit(c)? };
        ascii.push(mapped);
        prev = Some(mapped);
    }
    let lowered = ascii.to_ascii_lowercase();
    let unsigned = lowered.strip_prefix(['+', '-']).unwrap_or(&lowered);
    let special = matches!(unsigned, "inf" | "infinity" | "nan");
    if !special
        && !unsigned
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | '+' | '-'))
    {
        return None;
    }
    lowered.parse::<f64>().ok()
}

/// Splits a finite, non-zero `f64` into its shortest round-trip digits and the decimal
/// exponent of the first digit (`value = 0.d1d2d3... * 10^(exp + 1)`).
fn shortest_digits(x: f64) -> (String, i32) {
    let mut buf = ryu::Buffer::new();
    let text = buf.format_finite(x.abs());
    let (mantissa, exp) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (text, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits: String = int_part.chars().chain(frac_part.chars()).collect();
    let mut point = i32::try_from(int_part.len()).unwrap_or(0) + exp;
    let leading = digits.len() - digits.trim_start_matches('0').len();
    digits.drain(..leading);
    point -= i32::try_from(leading).unwrap_or(0);
    let trimmed_len = digits.trim_end_matches('0').len();
    digits.truncate(trimmed_len);
    if digits.is_empty() {
        digits.push('0');
    }
    (digits, point - 1)
}

/// Shortest round-trip text of a float: fixed notation with at least one fractional digit
/// (`1.0`) for exponents -4..16, otherwise scientific with a signed two-digit exponent
/// (`1e+16`, `1e-05`); `inf`, `-inf`, `nan`.
#[must_use]
pub fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_owned();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0.0");
    }
    let (digits, exp) = shortest_digits(x);
    let body = if (-4..16).contains(&exp) {
        fixed_from_digits(&digits, exp, true)
    } else {
        scientific_from_digits(&digits, exp)
    };
    format!("{sign}{body}")
}

/// Places a decimal point in `digits` for exponent `exp` (of the first digit).
fn fixed_from_digits(digits: &str, exp: i32, force_point: bool) -> String {
    let n = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let mut out = String::new();
    if exp < 0 {
        out.push_str("0.");
        for _ in 0..(-exp - 1) {
            out.push('0');
        }
        out.push_str(digits);
    } else if exp + 1 >= n {
        out.push_str(digits);
        for _ in 0..(exp + 1 - n) {
            out.push('0');
        }
        if force_point {
            out.push_str(".0");
        }
    } else {
        let split = usize::try_from(exp + 1).unwrap_or(0);
        out.push_str(digits.get(..split).unwrap_or(""));
        out.push('.');
        out.push_str(digits.get(split..).unwrap_or(""));
    }
    out
}

fn scientific_from_digits(digits: &str, exp: i32) -> String {
    let mut out = String::new();
    out.push_str(digits.get(..1).unwrap_or("0"));
    if digits.len() > 1 {
        out.push('.');
        out.push_str(digits.get(1..).unwrap_or(""));
    }
    let sign = if exp < 0 { '-' } else { '+' };
    let _ = write!(out, "e{sign}{:02}", exp.unsigned_abs());
    out
}

/// [`format_general`] with 6 significant digits.
#[must_use]
pub fn format_g(x: f64) -> String {
    format_general(x, 6)
}

/// `precision` significant digits (at least 1), trailing zeros dropped; fixed notation for
/// exponents -4..precision, otherwise scientific with a signed two-digit exponent.
#[must_use]
pub fn format_general(x: f64, precision: usize) -> String {
    if x.is_nan() {
        return "nan".to_owned();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let precision = precision.max(1);
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0");
    }
    // Correctly rounded to `precision` significant digits.
    let sci = format!("{:.*e}", precision - 1, x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let p = i32::try_from(precision).unwrap_or(i32::MAX);
    let body = if (-4..p).contains(&exp) {
        fixed_from_digits(digits, exp, false)
    } else {
        scientific_from_digits(digits, exp)
    };
    format!("{sign}{body}")
}

/// Fixed notation with `precision` fractional digits, rounding half to even on the exact
/// binary value; `inf`, `-inf`, `nan`.
#[must_use]
pub fn format_fixed(x: f64, precision: usize) -> String {
    if x.is_nan() {
        return "nan".to_owned();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    format!("{x:.precision$}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace() {
        assert_eq!(strip("\u{a0} x \u{1c}"), "x");
        assert_eq!(
            split_whitespace(" a\u{2003}b  c ").collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(collapse_whitespace("  a \n b  "), "a b");
        assert!(!is_space('\u{200b}'));
    }

    #[test]
    fn ints() {
        assert_eq!(parse_int(" +12 "), Some(WideInt::Small(12)));
        assert_eq!(parse_int("1_000"), Some(WideInt::Small(1000)));
        assert_eq!(parse_int("\u{661}\u{662}"), Some(WideInt::Small(12)));
        assert_eq!(parse_int("_1"), None);
        assert_eq!(parse_int("1_"), None);
        assert_eq!(parse_int("1__0"), None);
        assert_eq!(parse_int("- 1"), None);
        assert_eq!(parse_int("\u{1c}1"), None);
        assert_eq!(parse_int("\u{85} 1"), Some(WideInt::Small(1)));
        assert_eq!(parse_int("-0"), Some(WideInt::Small(0)));
        assert_eq!(parse_int(""), None);
        assert_eq!(parse_int("+"), None);
        let big = parse_int("99999999999999999999").unwrap();
        assert_eq!(big.as_i64(), None);
        assert_eq!(big.to_string(), "99999999999999999999");
        assert_eq!(parse_int(&"1".repeat(4301)), None);
        assert!(parse_int(&"1".repeat(4300)).is_some());
        assert!(WideInt::Small(5) < big);
        assert!(parse_int("-99999999999999999999").unwrap() < WideInt::Small(-5));
    }

    #[test]
    fn floats() {
        assert_eq!(parse_float(" 1_0.5 "), Some(10.5));
        assert_eq!(parse_float("-inf"), Some(f64::NEG_INFINITY));
        assert!(parse_float("nan").is_some_and(f64::is_nan));
        assert_eq!(parse_float("1e3"), Some(1000.0));
        assert_eq!(parse_float("abc"), None);
        assert_eq!(parse_float("1_"), None);
        assert_eq!(float_repr(1e16), "1e+16");
        assert_eq!(float_repr(1e15), "1000000000000000.0");
        assert_eq!(float_repr(0.0001), "0.0001");
        assert_eq!(float_repr(0.00001), "1e-05");
        assert_eq!(float_repr(-1.5), "-1.5");
        assert_eq!(float_repr(-0.0), "-0.0");
        assert_eq!(format_g(55.0), "55");
        assert_eq!(format_g(0.01), "0.01");
        assert_eq!(format_g(3.5), "3.5");
        assert_eq!(format_g(1e-5), "1e-05");
        assert_eq!(format_g(1_234_567.0), "1.23457e+06");
        assert_eq!(format_fixed(2.5, 0), "2");
        assert_eq!(format_fixed(0.25, 1), "0.2");
    }
}
