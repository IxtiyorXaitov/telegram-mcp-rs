//! String plumbing shared by the Markdown and HTML parsers.
//!
//! Both parsers work on a "surrogated" string: every astral character is split
//! into its two UTF-16 surrogates ([`add_surrogate`]), so that lengths and
//! indices count UTF-16 code units, which is what Telegram's entity offsets
//! use. Some code paths then append real astral characters again (HTML
//! character references, URLs), and those count as a single unit.
//!
//! The string is a `Vec<u32>` with one element per unit. Values
//! `0xD800..=0xDFFF` are surrogate halves, values above `0xFFFF` are real
//! astral characters.

use tl_api::enums::MessageEntity;
use tl_api::types;

use super::unicode_tables::{DECIMAL_ZEROS, WHITESPACE};

/// Splits `s` into UTF-16 code units, one element each.
pub(super) fn add_surrogate(s: &str) -> Vec<u32> {
    s.encode_utf16().map(u32::from).collect()
}

/// Appends a plain (not surrogated) string: one element per character.
pub(super) fn push_chars(out: &mut Vec<u32>, s: &str) {
    out.extend(s.chars().map(u32::from));
}

/// Joins surrogate pairs back into a string; unpaired surrogates turn into
/// U+FFFD.
pub(super) fn del_surrogate(units: &[u32]) -> String {
    let mut utf16: Vec<u16> = Vec::with_capacity(units.len());
    for &u in units {
        if let Ok(unit) = u16::try_from(u) {
            utf16.push(unit);
        } else {
            let ch = char::from_u32(u).unwrap_or(char::REPLACEMENT_CHARACTER);
            let mut buf = [0u16; 2];
            utf16.extend_from_slice(ch.encode_utf16(&mut buf));
        }
    }
    String::from_utf16_lossy(&utf16)
}

const fn is_high_surrogate(u: u32) -> bool {
    matches!(u, 0xD800..=0xDBFF)
}

const fn is_surrogate(u: u32) -> bool {
    matches!(u, 0xD800..=0xDFFF)
}

/// Whether `index` falls between the two halves of a surrogate pair. Note the
/// `1 < index` lower bound: an index of 1 is never reported.
pub(super) fn within_surrogate(text: &[u32], index: i64) -> bool {
    if index <= 1 || index >= to_i64(text.len()) {
        return false;
    }
    let Ok(idx) = usize::try_from(index) else {
        return false;
    };
    let prev = idx.checked_sub(1).and_then(|p| text.get(p)).copied();
    let cur = text.get(idx).copied();
    matches!((prev, cur), (Some(p), Some(c)) if is_high_surrogate(p) && is_surrogate(c))
}

/// Whether a code point is whitespace (see [`WHITESPACE`]).
pub(super) fn is_space_char(u: u32) -> bool {
    WHITESPACE.binary_search(&u).is_ok()
}

/// Strips whitespace (see [`is_space_char`]) from both ends.
pub(super) fn strip_chars(s: &[u32]) -> &[u32] {
    let start = s.iter().position(|&u| !is_space_char(u)).unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&u| !is_space_char(u))
        .map_or(start, |p| p + 1);
    s.get(start..end).unwrap_or_default()
}

/// Normalises a slice bound against a sequence of length `len`: a negative
/// bound counts from the end, and the result is clamped to `0..=len`.
pub(super) fn char_index(at: i64, len: usize) -> usize {
    let len_i = to_i64(len);
    let at = if at < 0 { at.saturating_add(len_i) } else { at };
    if at <= 0 {
        0
    } else if at >= len_i {
        len
    } else {
        usize::try_from(at).unwrap_or(len)
    }
}

/// `seq[start..end]` with bounds normalised by [`char_index`]; empty when
/// `start >= end`.
pub(super) fn char_slice(seq: &[u32], start: i64, end: i64) -> &[u32] {
    let a = char_index(start, seq.len());
    let b = char_index(end, seq.len());
    if a >= b {
        &[]
    } else {
        seq.get(a..b).unwrap_or_default()
    }
}

pub(super) fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn clamp_i32(n: i64) -> i32 {
    i32::try_from(n).unwrap_or(if n < 0 { i32::MIN } else { i32::MAX })
}

/// Compares code points with an ASCII literal.
pub(super) fn eq_ascii(units: &[u32], lit: &str) -> bool {
    units.len() == lit.len()
        && units
            .iter()
            .zip(lit.bytes())
            .all(|(&u, b)| u == u32::from(b))
}

/// Whether `units[at..]` starts with the ASCII literal `lit`.
pub(super) fn starts_with_ascii(units: &[u32], at: usize, lit: &str) -> bool {
    units.get(at..).is_some_and(|rest| {
        rest.len() >= lit.len() && eq_ascii(rest.get(..lit.len()).unwrap_or_default(), lit)
    })
}

/// Unicode lowercase applied per code point. Surrogate halves are kept.
pub(super) fn lower_str(units: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(units.len());
    for &u in units {
        match char::from_u32(u) {
            Some(c) => out.extend(c.to_lowercase().map(u32::from)),
            None => out.push(u),
        }
    }
    out
}

/// Value of a Unicode decimal digit (category `Nd`).
pub(super) fn decimal_value(u: u32) -> Option<u32> {
    let idx = DECIMAL_ZEROS.partition_point(|&z| z <= u);
    let zero = *DECIMAL_ZEROS.get(idx.checked_sub(1)?)?;
    let d = u - zero;
    (d < 10).then_some(d)
}

/// Outcome of [`parse_int_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WideInt {
    Value(i64),
    /// A valid integer literal outside the `i64` range.
    OutOfRange,
    /// Not an integer literal, or more than [`MAX_STR_DIGITS`] digits.
    Invalid,
}

/// Longest decimal number, in digits, that is converted; longer ones are
/// rejected.
pub(super) const MAX_STR_DIGITS: usize = 4300;

/// Parses a base-10 integer: surrounding whitespace, a sign, single `_`
/// between digits and Unicode decimal digits are accepted; anything else, or
/// more than [`MAX_STR_DIGITS`] digits, is [`WideInt::Invalid`].
pub(super) fn parse_int_text(s: &[u32]) -> WideInt {
    // Normalise to ASCII first: ASCII stays as is, other whitespace becomes
    // ' ', other decimal digits become their ASCII digit.
    let mut ascii = Vec::with_capacity(s.len());
    for &u in s {
        if u < 127 {
            ascii.push(u8::try_from(u).unwrap_or(b'?'));
        } else if is_space_char(u) {
            ascii.push(b' ');
        } else if let Some(d) = decimal_value(u) {
            ascii.push(b'0' + u8::try_from(d).unwrap_or(0));
        } else {
            return WideInt::Invalid;
        }
    }
    // Parse the ASCII form. Only ASCII whitespace is skipped here.
    let is_space = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let mut i = 0;
    while ascii.get(i).copied().is_some_and(is_space) {
        i += 1;
    }
    let negative = match ascii.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let mut value: i128 = 0;
    let mut digits = 0usize;
    let mut overflow = false;
    let mut prev_digit = false;
    while let Some(&b) = ascii.get(i) {
        if b.is_ascii_digit() {
            digits += 1;
            prev_digit = true;
            if !overflow {
                value = value * 10 + i128::from(b - b'0');
                if value > i128::from(i64::MAX) + 1 {
                    overflow = true;
                }
            }
        } else if b == b'_' {
            let next_is_digit = ascii.get(i + 1).is_some_and(u8::is_ascii_digit);
            if !prev_digit || !next_is_digit {
                return WideInt::Invalid;
            }
            prev_digit = false;
        } else {
            break;
        }
        i += 1;
    }
    if digits == 0 {
        return WideInt::Invalid;
    }
    while ascii.get(i).copied().is_some_and(is_space) {
        i += 1;
    }
    if i != ascii.len() || digits > MAX_STR_DIGITS {
        return WideInt::Invalid;
    }
    let signed = if negative { -value } else { value };
    match i64::try_from(signed) {
        Ok(v) if !overflow => WideInt::Value(v),
        _ => WideInt::OutOfRange,
    }
}

/// An entity while a parser is still moving it around. Offsets and lengths are
/// kept wide so intermediate arithmetic cannot overflow.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Ent {
    pub(super) kind: Kind,
    pub(super) offset: i64,
    pub(super) length: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Kind {
    Bold,
    Italic,
    Code,
    Pre(String),
    TextUrl(String),
    Url,
    Email,
    Underline,
    Strike,
    Blockquote(bool),
    /// `None` when the id given in the source does not fit in an `i64`.
    CustomEmoji(Option<i64>),
}

impl Ent {
    pub(super) fn new(kind: Kind, offset: i64, length: i64) -> Self {
        Self {
            kind,
            offset,
            length,
        }
    }

    /// Converts to the TL type. Returns `None` for a custom emoji whose id is
    /// out of range.
    pub(super) fn into_tl(self) -> Option<MessageEntity> {
        let offset = clamp_i32(self.offset);
        let length = clamp_i32(self.length);
        Some(match self.kind {
            Kind::Bold => {
                MessageEntity::Bold(Box::new(types::MessageEntityBold { offset, length }))
            }
            Kind::Italic => {
                MessageEntity::Italic(Box::new(types::MessageEntityItalic { offset, length }))
            }
            Kind::Code => {
                MessageEntity::Code(Box::new(types::MessageEntityCode { offset, length }))
            }
            Kind::Pre(language) => MessageEntity::Pre(Box::new(types::MessageEntityPre {
                offset,
                length,
                language,
            })),
            Kind::TextUrl(url) => MessageEntity::TextUrl(Box::new(types::MessageEntityTextUrl {
                offset,
                length,
                url,
            })),
            Kind::Url => MessageEntity::Url(Box::new(types::MessageEntityUrl { offset, length })),
            Kind::Email => {
                MessageEntity::Email(Box::new(types::MessageEntityEmail { offset, length }))
            }
            Kind::Underline => {
                MessageEntity::Underline(Box::new(types::MessageEntityUnderline { offset, length }))
            }
            Kind::Strike => {
                MessageEntity::Strike(Box::new(types::MessageEntityStrike { offset, length }))
            }
            Kind::Blockquote(collapsed) => {
                MessageEntity::Blockquote(Box::new(types::MessageEntityBlockquote {
                    collapsed,
                    offset,
                    length,
                }))
            }
            Kind::CustomEmoji(id) => {
                MessageEntity::CustomEmoji(Box::new(types::MessageEntityCustomEmoji {
                    offset,
                    length,
                    document_id: id?,
                }))
            }
        })
    }
}

/// Strips whitespace from both ends of `text`,
/// shifting, shrinking or dropping entities to match, and drops empty ones.
pub(super) fn strip_text(text: &mut Vec<u32>, entities: &mut Vec<Ent>) {
    let lead = text
        .iter()
        .position(|&u| !is_space_char(u))
        .unwrap_or(text.len());
    let trail_start = text
        .iter()
        .rposition(|&u| !is_space_char(u))
        .map_or(lead, |p| p + 1);
    text.truncate(trail_start);
    text.drain(..lead);
    if entities.is_empty() {
        return;
    }
    let left_offset = to_i64(lead);
    let len_final = to_i64(text.len());

    let mut i = entities.len();
    while i > 0 {
        i -= 1;
        let Some(e) = entities.get_mut(i) else {
            continue;
        };
        if e.length == 0 {
            entities.remove(i);
            continue;
        }
        if e.offset + e.length > left_offset {
            if e.offset >= left_offset {
                e.offset -= left_offset;
            } else {
                e.length = e.offset + e.length - left_offset;
                e.offset = 0;
            }
        } else {
            entities.remove(i);
            continue;
        }
        if e.offset + e.length <= len_final {
            continue;
        }
        if e.offset >= len_final {
            entities.remove(i);
        } else {
            e.length = len_final - e.offset;
        }
    }
}

/// Finds `needle` in `hay` starting at `from`; an empty needle matches at `from`.
pub(super) fn find_seq(hay: &[u32], needle: &[u32], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= hay.len()).then_some(from);
    }
    let rest = hay.get(from..)?;
    rest.windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Finds a single code point in `hay` starting at `from`.
pub(super) fn find_unit(hay: &[u32], needle: u32, from: usize) -> Option<usize> {
    hay.get(from..)?
        .iter()
        .position(|&u| u == needle)
        .map(|p| p + from)
}
