//! Value model behind `to_dict`, `str()` and `stringify()` of TL objects.
//!
//! `str()` prints an object as `Name(field=value, ...)`; `stringify()` is the same with one field
//! per line, indented with tabs. Scalars use a fixed literal syntax: `None`, `True` / `False`,
//! quoted strings with escapes, `b'..'` bytes, shortest round-trip floats and
//! `datetime.datetime(..., tzinfo=datetime.timezone.utc)` for dates.

use std::fmt::Write as _;

/// A value inside the `to_dict()` tree of a TL object.
#[derive(Debug, Clone, PartialEq)]
pub enum PrettyValue {
    /// `None`.
    None,
    /// `True` / `False`.
    Bool(bool),
    /// `int`.
    Int(i64),
    /// Arbitrary precision `int` already rendered in decimal (int128/int256).
    BigInt(String),
    /// `float`.
    Float(f64),
    /// `str`.
    Str(String),
    /// `bytes`.
    Bytes(Vec<u8>),
    /// A TL `date` field: `None` when 0, else a UTC date-time.
    Date(i32),
    /// `list`.
    List(Vec<PrettyValue>),
    /// `dict` produced by `to_dict()`: `{'_': name, field: value, ...}`.
    Object {
        /// Class name (`InputPeerUser`, `GetHistoryRequest`).
        name: &'static str,
        /// Fields in reflection order (required first, then flagged ones and `random_id`).
        fields: Vec<(&'static str, PrettyValue)>,
    },
}

impl PrettyValue {
    /// Single-line form, `Name(field=value, ...)`.
    #[must_use]
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        pretty_inline(self, &mut out);
        out
    }

    /// Multi-line form: one field per line, nested values indented with tabs.
    #[must_use]
    pub fn stringify(&self) -> String {
        let mut out = String::new();
        pretty_indent(self, 0, &mut out);
        out
    }

    /// Literal form of this value as it appears inside `to_dict()` output (objects as
    /// `{'_': 'Name', 'field': value}`).
    #[must_use]
    pub fn repr(&self) -> String {
        let mut out = String::new();
        repr_into(self, &mut out);
        out
    }
}

fn pretty_inline(v: &PrettyValue, out: &mut String) {
    match v {
        PrettyValue::Object { name, fields } => {
            out.push_str(name);
            out.push('(');
            for (i, (k, val)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
                out.push('=');
                pretty_inline(val, out);
            }
            out.push(')');
        }
        PrettyValue::List(items) => {
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                pretty_inline(x, out);
            }
            out.push(']');
        }
        other => repr_into(other, out),
    }
}

fn tabs(n: usize, out: &mut String) {
    out.extend(std::iter::repeat_n('\t', n));
}

fn pretty_indent(v: &PrettyValue, indent: usize, out: &mut String) {
    match v {
        PrettyValue::Object { name, fields } => {
            out.push_str(name);
            out.push('(');
            // An object always gets the newline/indent block, even without fields; the
            // trailing ",\n" is removed only if a field wrote one.
            out.push('\n');
            let inner = indent.saturating_add(1);
            let mut wrote = false;
            for (k, val) in fields {
                tabs(inner, out);
                out.push_str(k);
                out.push('=');
                pretty_indent(val, inner, out);
                out.push_str(",\n");
                wrote = true;
            }
            if wrote {
                out.truncate(out.len().saturating_sub(2));
            } else {
                // No fields: drop the '\n' written after '(' so the result is `Name(\n)`.
                out.pop();
            }
            out.push('\n');
            tabs(indent, out);
            out.push(')');
        }
        PrettyValue::List(items) => {
            out.push_str("[\n");
            let inner = indent.saturating_add(1);
            for x in items {
                tabs(inner, out);
                pretty_indent(x, inner, out);
                out.push_str(",\n");
            }
            tabs(indent, out);
            out.push(']');
        }
        other => repr_into(other, out),
    }
}

fn repr_into(v: &PrettyValue, out: &mut String) {
    match v {
        PrettyValue::None | PrettyValue::Date(0) => out.push_str("None"),
        PrettyValue::Bool(true) => out.push_str("True"),
        PrettyValue::Bool(false) => out.push_str("False"),
        PrettyValue::Int(i) => {
            let _ = write!(out, "{i}");
        }
        PrettyValue::BigInt(s) => out.push_str(s),
        PrettyValue::Float(f) => out.push_str(&float_repr(*f)),
        PrettyValue::Str(s) => str_repr(s, out),
        PrettyValue::Bytes(b) => bytes_repr(b, out),
        PrettyValue::Date(ts) => datetime_repr(*ts, out),
        PrettyValue::List(items) => {
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                repr_into(x, out);
            }
            out.push(']');
        }
        PrettyValue::Object { name, fields } => {
            out.push_str("{'_': ");
            str_repr(name, out);
            for (k, val) in fields {
                out.push_str(", ");
                str_repr(k, out);
                out.push_str(": ");
                repr_into(val, out);
            }
            out.push('}');
        }
    }
}

/// Shortest round-trip text of a float: `1.0`, `0.0001`, `1e-05`, `1e+16`, `nan`, `inf`.
#[must_use]
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    // Shortest round-trip digits from Rust's LowerExp, laid out in positional notation unless
    // exp < -4 or exp >= 16, which use scientific notation with a two-digit exponent.
    let e = format!("{f:e}");
    let (mant, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if !(-4..16).contains(&exp) {
        let (first, rest) = digits.split_at(1.min(digits.len()));
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let _ = write!(
            out,
            "e{}{:02}",
            if exp < 0 { '-' } else { '+' },
            exp.unsigned_abs()
        );
    } else if exp < 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n(
            '0',
            usize::try_from(-exp - 1).unwrap_or(0),
        ));
        out.push_str(&digits);
    } else {
        let point = usize::try_from(exp + 1).unwrap_or(0);
        if digits.len() > point {
            let (a, b) = digits.split_at(point);
            out.push_str(a);
            out.push('.');
            out.push_str(b);
        } else {
            out.push_str(&digits);
            out.extend(std::iter::repeat_n('0', point - digits.len()));
            out.push_str(".0");
        }
    }
    out
}

/// Whether a character is printed as is in a string literal (otherwise it is escaped).
///
/// Exact for ASCII, Latin-1, the common format/separator characters and private-use areas.
/// Unassigned code points (category `Cn`) are treated as printable; see CHANGELOG known gaps.
#[must_use]
pub fn is_printable(c: char) -> bool {
    let u = u32::from(c);
    if u < 0x20 || (0x7f..0xa1).contains(&u) || u == 0xad {
        return false;
    }
    if u < 0x100 {
        return true;
    }
    !matches!(u,
        0x0600..=0x0605 | 0x061c | 0x06dd | 0x070f | 0x0890..=0x0891 | 0x08e2 | 0x1680 | 0x180e
        | 0x2000..=0x200f | 0x2028..=0x202f | 0x205f..=0x2064 | 0x2066..=0x206f | 0x3000
        | 0xd800..=0xf8ff | 0xfeff | 0xfff9..=0xfffb | 0x110bd | 0x110cd | 0x13430..=0x1343f
        | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f
        | 0xf_0000..=0xf_fffd | 0x10_0000..=0x10_fffd)
}

/// Quoted string literal: single quotes unless the text has `'` and no `"`; `\\`, `\n`, `\r`,
/// `\t` and the quote are escaped, non-printable characters become `\xNN`, `\uNNNN` or
/// `\UNNNNNNNN`.
pub fn str_repr(s: &str, out: &mut String) {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c => {
                let u = u32::from(c);
                let _ = if u < 0x100 {
                    write!(out, "\\x{u:02x}")
                } else if u < 0x1_0000 {
                    write!(out, "\\u{u:04x}")
                } else {
                    write!(out, "\\U{u:08x}")
                };
            }
        }
    }
    out.push(quote);
}

/// Bytes literal `b'..'`: printable ASCII as is, `\\`, `\n`, `\r`, `\t` and the quote escaped,
/// everything else as `\xNN`.
pub fn bytes_repr(b: &[u8], out: &mut String) {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    out.push('b');
    out.push(quote);
    for &x in b {
        match x {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            x if char::from(x) == quote => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7e => out.push(char::from(x)),
            x => {
                let _ = write!(out, "\\x{x:02x}");
            }
        }
    }
    out.push(quote);
}

/// Civil date-time (UTC) from a unix timestamp.
#[must_use]
pub fn civil_from_unix(ts: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    // Howard Hinnant's days_from_civil inverse.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let to_u32 = |v: i64| u32::try_from(v).unwrap_or(0);
    (
        y,
        to_u32(m),
        to_u32(d),
        to_u32(secs / 3600),
        to_u32(secs % 3600 / 60),
        to_u32(secs % 60),
    )
}

fn datetime_repr(ts: i32, out: &mut String) {
    let (y, mo, d, h, mi, s) = civil_from_unix(i64::from(ts));
    let _ = write!(out, "datetime.datetime({y}, {mo}, {d}, {h}, {mi}");
    if s != 0 {
        let _ = write!(out, ", {s}");
    }
    out.push_str(", tzinfo=datetime.timezone.utc)");
}

/// ISO 8601 form of a TL date in UTC: `2024-05-06T07:08:09+00:00`.
#[must_use]
pub fn date_isoformat(ts: i32) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(i64::from(ts));
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

/// Decimal rendering of a little-endian two's-complement integer (how int128/int256 values are
/// shown).
#[must_use]
pub fn le_signed_to_decimal(bytes: &[u8]) -> String {
    let negative = bytes.last().is_some_and(|b| b & 0x80 != 0);
    // magnitude, big-endian u32 limbs
    let mut mag: Vec<u8> = bytes.iter().rev().copied().collect();
    if negative {
        // two's complement negate
        let mut carry = 1u16;
        for b in mag.iter_mut().rev() {
            let v = u16::from(!*b) + carry;
            *b = (v & 0xff) as u8;
            carry = v >> 8;
        }
    }
    let mut digits = Vec::new();
    while mag.iter().any(|&b| b != 0) {
        let mut rem = 0u32;
        for b in &mut mag {
            let cur = (rem << 8) | u32::from(*b);
            *b = u8::try_from(cur / 10).unwrap_or(0);
            rem = cur % 10;
        }
        digits.push(char::from(b'0' + u8::try_from(rem).unwrap_or(0)));
    }
    if digits.is_empty() {
        return "0".into();
    }
    if negative {
        digits.push('-');
    }
    digits.iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_reprs() {
        for (f, s) in [
            (1.5, "1.5"),
            (1e16, "1e+16"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (123_456_789.0, "123456789.0"),
            (0.1, "0.1"),
            (-2.5e-7, "-2.5e-07"),
            (1e15, "1000000000000000.0"),
        ] {
            assert_eq!(float_repr(f), s);
        }
    }

    #[test]
    fn str_and_bytes_repr() {
        let r = |s: &str| {
            let mut o = String::new();
            str_repr(s, &mut o);
            o
        };
        assert_eq!(r("hi"), "'hi'");
        assert_eq!(r("it's"), "\"it's\"");
        assert_eq!(r("a'b\""), "'a\\'b\"'");
        assert_eq!(r("x\u{200b}\n"), "'x\\u200b\\n'");
        assert_eq!(r("привет 👋"), "'привет 👋'");
        let mut o = String::new();
        bytes_repr(b"a\x00'\xff", &mut o);
        assert_eq!(o, "b\"a\\x00'\\xff\"");
    }

    #[test]
    fn dates_and_objects() {
        let mut o = String::new();
        datetime_repr(1_700_000_000, &mut o);
        assert_eq!(
            o,
            "datetime.datetime(2023, 11, 14, 22, 13, 20, tzinfo=datetime.timezone.utc)"
        );
        let v = PrettyValue::Object {
            name: "PeerUser",
            fields: vec![
                ("user_id", PrettyValue::Int(5)),
                ("d", PrettyValue::Date(0)),
            ],
        };
        assert_eq!(v.pretty(), "PeerUser(user_id=5, d=None)");
        assert_eq!(v.stringify(), "PeerUser(\n\tuser_id=5,\n\td=None\n)");
        let empty = PrettyValue::Object {
            name: "InputPeerSelf",
            fields: vec![],
        };
        assert_eq!(empty.stringify(), "InputPeerSelf(\n)");
        assert_eq!(le_signed_to_decimal(&[0xff; 16]), "-1");
        assert_eq!(le_signed_to_decimal(&[1, 1]), "257");
    }
}
