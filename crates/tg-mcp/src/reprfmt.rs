//! Rendering of JSON values for validation error text.
//!
//! Validation errors show the offending input and a type name. Inputs are
//! written in a compact literal syntax: `None`, `True`/`False`, quoted strings
//! with escapes, `[...]` lists and `{...}` dicts; types are named `NoneType`,
//! `bool`, `int`, `float`, `str`, `list` and `dict`.

use std::fmt::Write as _;

use serde_json::Value;

/// Literal rendering of `value`, e.g. `{'a': [1, 2.5, None]}`.
#[must_use]
pub fn repr(value: &Value) -> String {
    let mut out = String::new();
    write_repr(&mut out, value);
    out
}

/// Type name of `value` as shown in `input_type=`.
#[must_use]
pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Shortens a long rendering: when it is longer than 50
/// bytes, keep the first 25 bytes and the last 24, joined by `...`, without
/// splitting a character.
#[must_use]
pub fn truncate_repr(repr: &str) -> String {
    const MAX: usize = 50;
    const HEAD: usize = MAX.div_ceil(2);
    const TAIL: usize = HEAD - 1;
    if repr.len() <= MAX {
        return repr.to_owned();
    }
    let mut head_end = HEAD;
    while !repr.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = repr.len() - TAIL;
    while !repr.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let head = repr.get(..head_end).unwrap_or_default();
    let tail = repr.get(tail_start..).unwrap_or_default();
    format!("{head}...{tail}")
}

fn write_repr(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                let _ = write!(out, "{i}");
            } else if let Some(u) = n.as_u64() {
                let _ = write!(out, "{u}");
            } else {
                out.push_str(&float_repr(n.as_f64().unwrap_or(f64::NAN)));
            }
        }
        Value::String(s) => out.push_str(&str_repr(s)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_repr(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&str_repr(key));
                out.push_str(": ");
                write_repr(out, item);
            }
            out.push('}');
        }
    }
}

/// Quoted rendering of a string: single quotes unless the text contains a
/// single quote and no double quote; backslash, tab, newline, carriage return
/// and the chosen quote are escaped, other non-printable characters become
/// `\xNN`, `\uNNNN` or `\UNNNNNNNN`.
#[must_use]
pub fn str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c => {
                let code = u32::from(c);
                let _ = if code < 0x100 {
                    write!(out, "\\x{code:02x}")
                } else if code < 0x1_0000 {
                    write!(out, "\\u{code:04x}")
                } else {
                    write!(out, "\\U{code:08x}")
                };
            }
        }
    }
    out.push(quote);
    out
}

/// Whether `c` is printed as is inside a quoted string.
///
/// Unicode categories Cc, Cf, Cs, Co, Cn, Zl, Zp and Zs (except the ASCII
/// space) count as non-printable. Without the full Unicode database we cover
/// the control, format, separator and private-use ranges plus the
/// noncharacters; unassigned code points elsewhere are rendered as printable.
fn is_printable(c: char) -> bool {
    let code = u32::from(c);
    !matches!(
        code,
        0x00..=0x1f
            | 0x7f..=0x9f
            | 0xa0
            | 0xad
            | 0x600..=0x605
            | 0x61c
            | 0x6dd
            | 0x70f
            | 0x890..=0x891
            | 0x8e2
            | 0x1680
            | 0x180e
            | 0x2000..=0x200f
            | 0x2028..=0x202f
            | 0x205f..=0x206f
            | 0x3000
            | 0xe000..=0xf8ff
            | 0xfdd0..=0xfdef
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x110bd
            | 0x110cd
            | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3
            | 0x1d173..=0x1d17a
            | 0xe0001
            | 0xe0020..=0xe007f
            | 0x000f_0000..=0x0010_ffff
    ) && (code & 0xfffe) != 0xfffe
}

/// Splits the shortest round-trip representation of a finite, non-zero `f`
/// into its significant decimal digits and the decimal exponent of the first
/// digit, e.g. `1234.5` becomes `("12345", 3)`.
fn decompose(formatted: &str) -> (String, i32) {
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((formatted, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent = exponent.parse::<i32>().unwrap_or(0);
    (digits, exponent)
}

/// Lays digits out as a decimal number: scientific notation when
/// the exponent is below -4 or at least `sci_from`, positional otherwise.
fn layout(negative: bool, digits: &str, exponent: i32, sci_from: i32, keep_point: bool) -> String {
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    if exponent < -4 || exponent >= sci_from {
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        let _ = write!(out, "e{sign}{:02}", exponent.unsigned_abs());
    } else if exponent < 0 {
        out.push_str("0.");
        for _ in 0..(-exponent - 1) {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        let int_len = usize::try_from(exponent).unwrap_or(0) + 1;
        if digits.len() <= int_len {
            out.push_str(digits);
            for _ in digits.len()..int_len {
                out.push('0');
            }
            if keep_point {
                out.push_str(".0");
            }
        } else {
            let (int_part, frac_part) = digits.split_at(int_len);
            out.push_str(int_part);
            out.push('.');
            out.push_str(frac_part);
        }
    }
    out
}

/// Shortest round-trip rendering of a float: positional below `1e16` and
/// down to `1e-4` (always with a fractional part, e.g. `3.0`), scientific
/// otherwise (`1e+16`, `1.5e-05`); `nan`, `inf` and `-inf` for non-finite.
#[must_use]
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".to_owned();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_owned();
    }
    let (digits, exponent) = decompose(&format!("{:e}", f.abs()));
    layout(f < 0.0, &digits, exponent, 16, true)
}

/// General format: six significant digits, trailing zeros dropped,
/// scientific notation for exponents below -4 or from 6 up.
#[must_use]
pub fn format_g(f: f64) -> String {
    if f.is_nan() {
        return "nan".to_owned();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    let (digits, exponent) = decompose(&format!("{:.5e}", f.abs()));
    layout(f < 0.0, &digits, exponent, 6, false)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn floats_render_shortest_round_trip() {
        let cases = [
            (1.0, "1.0"),
            (1.5, "1.5"),
            (0.1, "0.1"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (1.5e-7, "1.5e-07"),
            (0.0001, "0.0001"),
            (0.000_01, "1e-05"),
            (123_456_789.125, "123456789.125"),
            (1e20, "1e+20"),
            (-2.5, "-2.5"),
            (-0.0, "-0.0"),
            (1.234_567_890_123_456_7e22, "1.2345678901234568e+22"),
        ];
        for (value, expected) in cases {
            assert_eq!(float_repr(value), expected, "{value:e}");
        }
    }

    #[test]
    fn g_format_uses_six_significant_digits() {
        let cases = [
            (55.0, "55"),
            (55.5, "55.5"),
            (0.1, "0.1"),
            (1e-5, "1e-05"),
            (1_234_567.0, "1.23457e+06"),
            (123_456.0, "123456"),
            (0.000_123_4, "0.0001234"),
            (9.999_999, "10"),
        ];
        for (value, expected) in cases {
            assert_eq!(format_g(value), expected, "{value:e}");
        }
    }

    #[test]
    fn strings_pick_quotes_and_escape() {
        assert_eq!(str_repr("abc"), "'abc'");
        assert_eq!(str_repr("it's"), "\"it's\"");
        assert_eq!(str_repr("both ' and \""), "'both \\' and \"'");
        assert_eq!(str_repr("tab\tnew\nline\\"), "'tab\\tnew\\nline\\\\'");
        assert_eq!(str_repr("\u{7}\u{a0}"), "'\\x07\\xa0'");
        assert_eq!(str_repr("h\u{e9}llo \u{2713}"), "'h\u{e9}llo \u{2713}'");
        assert_eq!(str_repr("\u{200b}\u{10ffff}"), "'\\u200b\\U0010ffff'");
    }

    #[test]
    fn containers_render_as_literals() {
        let value = json!({"a": [1, 2.0, null, true], "b": {"c": "d"}});
        assert_eq!(repr(&value), "{'a': [1, 2.0, None, True], 'b': {'c': 'd'}}");
        assert_eq!(type_name(&value), "dict");
        assert_eq!(type_name(&json!(1.0)), "float");
        assert_eq!(type_name(&json!(1)), "int");
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let long = format!("'{}'", "x".repeat(60));
        assert_eq!(
            truncate_repr(&long),
            format!("'{}...{}'", "x".repeat(24), "x".repeat(23))
        );
        let accented = format!("'{}'", "\u{e9}".repeat(30));
        assert_eq!(
            truncate_repr(&accented),
            format!("'{}...{}'", "\u{e9}".repeat(12), "\u{e9}".repeat(11))
        );
        let head_split = format!("'{}\u{e9}{}'", "x".repeat(23), "z".repeat(40));
        assert_eq!(
            truncate_repr(&head_split),
            format!("'{}...{}'", "x".repeat(23), "z".repeat(23))
        );
        assert_eq!(truncate_repr("short"), "short");
    }
}
