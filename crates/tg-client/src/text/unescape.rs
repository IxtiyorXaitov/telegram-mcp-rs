//! HTML escaping and character reference decoding (HTML5 rules: named
//! references with and without `;`, numeric references with the standard
//! replacements for invalid code points).

use super::HtmlError;
use super::helpers::{MAX_STR_DIGITS, push_chars};
use super::unicode_tables::HTML5_ENTITIES;

const AMP: u32 = b'&' as u32;
const SEMI: u32 = b';' as u32;
const HASH: u32 = b'#' as u32;

/// Escapes `&`, `<`, `>`, `"` and `'` (as `&#x27;`) over code points.
pub(super) fn escape_into(out: &mut Vec<u32>, s: &[u32]) {
    for &u in s {
        match u {
            0x26 => push_chars(out, "&amp;"),
            0x3C => push_chars(out, "&lt;"),
            0x3E => push_chars(out, "&gt;"),
            0x22 => push_chars(out, "&quot;"),
            0x27 => push_chars(out, "&#x27;"),
            _ => out.push(u),
        }
    }
}

/// Escapes `&`, `<`, `>`, `"` and `'` (as `&#x27;`) in a Rust string.
pub(super) fn escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

fn is_ascii_digit(u: u32) -> bool {
    (0x30..=0x39).contains(&u)
}

fn is_hex_digit(u: u32) -> bool {
    char::from_u32(u).is_some_and(|c| c.is_ascii_hexdigit())
}

/// Characters a named reference may not contain: `[^\t\n\f <&#;]`.
fn ends_name(u: u32) -> bool {
    matches!(u, 0x09 | 0x0A | 0x0C | 0x20 | 0x3C | 0x26 | 0x23 | 0x3B)
}

/// Matches a character reference at `amp` (which holds `&`): `&#digits;`,
/// `&#xhex;` or `&name;` (the `;` is optional). Returns the end of the match.
fn match_charref(s: &[u32], amp: usize) -> Option<usize> {
    let p = amp + 1;
    let at = |i: usize| s.get(i).copied();
    if at(p) == Some(HASH) {
        let mut q;
        if at(p + 1).is_some_and(is_ascii_digit) {
            q = p + 1;
            while at(q).is_some_and(is_ascii_digit) {
                q += 1;
            }
        } else if matches!(at(p + 1), Some(0x58 | 0x78)) && at(p + 2).is_some_and(is_hex_digit) {
            q = p + 2;
            while at(q).is_some_and(is_hex_digit) {
                q += 1;
            }
        } else {
            return None;
        }
        if at(q) == Some(SEMI) {
            q += 1;
        }
        return Some(q);
    }
    let mut q = p;
    while q - p < 32 && at(q).is_some_and(|u| !ends_name(u)) {
        q += 1;
    }
    if q == p {
        return None;
    }
    if at(q) == Some(SEMI) {
        q += 1;
    }
    Some(q)
}

/// Accumulates digits in `radix`, saturating just above the largest code point.
fn number(digits: &[u32], radix: u32) -> u32 {
    let mut n: u32 = 0;
    for &u in digits {
        let d = char::from_u32(u)
            .and_then(|c| c.to_digit(radix))
            .unwrap_or(0);
        n = n.saturating_mul(radix).saturating_add(d).min(0x11_0000);
    }
    n
}

fn invalid_charref(num: u32) -> Option<u32> {
    Some(match num {
        0x00 => 0xFFFD,
        0x0D => 0x0D,
        0x80 => 0x20AC,
        0x81 => 0x81,
        0x82 => 0x201A,
        0x83 => 0x0192,
        0x84 => 0x201E,
        0x85 => 0x2026,
        0x86 => 0x2020,
        0x87 => 0x2021,
        0x88 => 0x02C6,
        0x89 => 0x2030,
        0x8A => 0x0160,
        0x8B => 0x2039,
        0x8C => 0x0152,
        0x8D => 0x8D,
        0x8E => 0x017D,
        0x8F => 0x8F,
        0x90 => 0x90,
        0x91 => 0x2018,
        0x92 => 0x2019,
        0x93 => 0x201C,
        0x94 => 0x201D,
        0x95 => 0x2022,
        0x96 => 0x2013,
        0x97 => 0x2014,
        0x98 => 0x02DC,
        0x99 => 0x2122,
        0x9A => 0x0161,
        0x9B => 0x203A,
        0x9C => 0x0153,
        0x9D => 0x9D,
        0x9E => 0x017E,
        0x9F => 0x0178,
        _ => return None,
    })
}

fn invalid_codepoint(num: u32) -> bool {
    matches!(num, 0x1..=0x8 | 0xB | 0xE..=0x1F | 0x7F..=0x9F | 0xFDD0..=0xFDEF)
        || (num & 0xFFFE == 0xFFFE && num <= 0x10_FFFF)
}

fn lookup(name: &[u32]) -> Option<&'static str> {
    let mut key = String::with_capacity(name.len());
    for &u in name {
        key.push(char::from_u32(u).filter(char::is_ascii)?);
    }
    HTML5_ENTITIES
        .binary_search_by(|(k, _)| k.cmp(&key.as_str()))
        .ok()
        .and_then(|i| HTML5_ENTITIES.get(i))
        .map(|(_, v)| *v)
}

/// Decodes one matched reference (everything after the `&`). An unknown name
/// decodes its longest known prefix and keeps the rest; failing that, the
/// reference stays as written.
fn replace_charref(group: &[u32], out: &mut Vec<u32>) -> Result<(), HtmlError> {
    if group.first() == Some(&HASH) {
        let body = group.get(1..).unwrap_or_default();
        let body = body.strip_suffix(&[SEMI]).unwrap_or(body);
        let num = match body.split_first() {
            Some((&x, hex)) if x == 0x58 || x == 0x78 => number(hex, 16),
            _ => {
                if body.len() > MAX_STR_DIGITS {
                    return Err(HtmlError::NumericReferenceTooLong);
                }
                number(body, 10)
            }
        };
        if let Some(rep) = invalid_charref(num) {
            out.push(rep);
        } else if (0xD800..=0xDFFF).contains(&num) || num > 0x10_FFFF {
            out.push(0xFFFD);
        } else if !invalid_codepoint(num) {
            out.push(num);
        }
        return Ok(());
    }
    if let Some(v) = lookup(group) {
        push_chars(out, v);
        return Ok(());
    }
    for x in (2..group.len()).rev() {
        if let Some(v) = lookup(group.get(..x).unwrap_or_default()) {
            push_chars(out, v);
            out.extend_from_slice(group.get(x..).unwrap_or_default());
            return Ok(());
        }
    }
    out.push(AMP);
    out.extend_from_slice(group);
    Ok(())
}

/// Decodes every character reference in `s`.
///
/// # Errors
///
/// [`HtmlError::NumericReferenceTooLong`] for a decimal reference with more
/// than 4300 digits.
pub(super) fn unescape(s: &[u32]) -> Result<Vec<u32>, HtmlError> {
    if !s.contains(&AMP) {
        return Ok(s.to_vec());
    }
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while let Some(&u) = s.get(i) {
        if u != AMP {
            out.push(u);
            i += 1;
            continue;
        }
        if let Some(end) = match_charref(s, i) {
            replace_charref(s.get(i + 1..end).unwrap_or_default(), &mut out)?;
            i = end;
        } else {
            out.push(AMP);
            i += 1;
        }
    }
    Ok(out)
}
