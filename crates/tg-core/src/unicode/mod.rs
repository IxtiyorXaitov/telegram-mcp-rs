//! Unicode properties and transforms pinned to Unicode 15.1.
//!
//! Rust's own `char` methods follow whatever Unicode version the toolchain ships, and the
//! published crates pin other versions again. Every text rule that decides what a client sees
//! (sanitizing, allowlist keys, alias keys, title matching) goes through these tables instead,
//! so results do not change with the toolchain. The tables are fixed data.

#[rustfmt::skip]
mod tables;

use std::cmp::Ordering;

/// Unicode version of the tables.
pub const UNICODE_VERSION: &str = tables::UNICODE_VERSION;

fn in_ranges(table: &[(u32, u32)], c: char) -> bool {
    let cp = u32::from(c);
    table
        .binary_search_by(|&(lo, hi)| {
            if hi < cp {
                Ordering::Less
            } else if lo > cp {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

fn lookup_map(table: &'static [(u32, &'static str)], c: char) -> Option<&'static str> {
    let cp = u32::from(c);
    table
        .binary_search_by_key(&cp, |&(k, _)| k)
        .ok()
        .and_then(|i| table.get(i))
        .map(|&(_, s)| s)
}

/// General category `So` (other symbol).
#[must_use]
pub fn is_other_symbol(c: char) -> bool {
    in_ranges(tables::SO, c)
}

/// General category `Cc` or `Cf`.
#[must_use]
pub fn is_control_or_format(c: char) -> bool {
    in_ranges(tables::CC_CF, c)
}

/// A letter or mark (`L*`/`M*`) of the scripts that spell words with ZWNJ: Arabic, Persian
/// and the Indic blocks. Characters outside those blocks are always `false`.
#[must_use]
pub fn is_zwnj_script_letter(c: char) -> bool {
    in_ranges(tables::LM_ZWNJ, c)
}

/// Whitespace: general category `Zs`, or bidi class `WS`, `B` or `S`.
#[must_use]
pub fn is_space(c: char) -> bool {
    in_ranges(tables::SPACE, c)
}

/// A digit: `Numeric_Type` `Digit` or `Decimal` (so superscripts such as `²` count).
#[must_use]
pub fn is_digit(c: char) -> bool {
    in_ranges(tables::DIGIT, c)
}

/// A word character: a letter (`L*`), a character with a numeric value (`Numeric_Type`
/// `Decimal`, `Digit` or `Numeric`), or `_`.
#[must_use]
pub fn is_word(c: char) -> bool {
    in_ranges(tables::WORD, c)
}

/// Decimal value of a digit (general category `Nd`).
#[must_use]
pub fn decimal_value(c: char) -> Option<u32> {
    let cp = u32::from(c);
    let idx = tables::DECIMAL
        .binary_search_by(|&(lo, hi, _)| {
            if hi < cp {
                Ordering::Less
            } else if lo > cp {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .ok()?;
    let &(lo, _, base) = tables::DECIMAL.get(idx)?;
    Some(base + (cp - lo))
}

/// `[a-z]` matched case-insensitively: ASCII letters plus the few characters whose case
/// mapping lands on one (U+0130, U+0131, U+017F and the Kelvin sign).
#[must_use]
pub fn is_icase_ascii_letter(c: char) -> bool {
    c.is_ascii_alphabetic() || tables::ICASE_AZ_EXTRA.contains(&u32::from(c))
}

fn is_cased(c: char) -> bool {
    in_ranges(tables::CASED, c)
}

fn is_case_ignorable(c: char) -> bool {
    in_ranges(tables::CASE_IGNORABLE, c)
}

/// Full Unicode lowercase mapping, including the final-sigma rule.
#[must_use]
pub fn lower(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '\u{3a3}' {
            out.push(if final_sigma(&chars, i) {
                '\u{3c2}'
            } else {
                '\u{3c3}'
            });
        } else if let Some(m) = lookup_map(tables::LOWER, c) {
            out.push_str(m);
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether U+03A3 at `index` lowercases to final sigma: a cased letter before it (skipping
/// case-ignorable characters) and none after.
fn final_sigma(chars: &[char], index: usize) -> bool {
    let before = chars
        .get(..index)
        .unwrap_or(&[])
        .iter()
        .rev()
        .find(|&&c| !is_case_ignorable(c));
    if !before.is_some_and(|&c| is_cased(c)) {
        return false;
    }
    let after = chars
        .get(index + 1..)
        .unwrap_or(&[])
        .iter()
        .find(|&&c| !is_case_ignorable(c));
    !after.is_some_and(|&c| is_cased(c))
}

/// Full Unicode uppercase mapping.
#[must_use]
pub fn upper(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_uppercase();
    }
    map_chars(s, tables::UPPER)
}

/// Full Unicode case folding.
#[must_use]
pub fn casefold(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    map_chars(s, tables::CASEFOLD)
}

fn map_chars(s: &str, table: &'static [(u32, &'static str)]) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match lookup_map(table, c) {
            Some(m) => out.push_str(m),
            None => out.push(c),
        }
    }
    out
}

fn combining_class(c: char) -> u8 {
    let cp = u32::from(c);
    tables::CCC
        .binary_search_by(|&(lo, hi, _)| {
            if hi < cp {
                Ordering::Less
            } else if lo > cp {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .ok()
        .and_then(|i| tables::CCC.get(i))
        .map_or(0, |&(_, _, v)| v)
}

const HANGUL_S_BASE: u32 = 0xAC00;
const HANGUL_L_BASE: u32 = 0x1100;
const HANGUL_V_BASE: u32 = 0x1161;
const HANGUL_T_BASE: u32 = 0x11A7;
const HANGUL_L_COUNT: u32 = 19;
const HANGUL_V_COUNT: u32 = 21;
const HANGUL_T_COUNT: u32 = 28;
const HANGUL_N_COUNT: u32 = HANGUL_V_COUNT * HANGUL_T_COUNT;
const HANGUL_S_COUNT: u32 = HANGUL_L_COUNT * HANGUL_N_COUNT;

fn decompose_into(c: char, out: &mut Vec<char>) {
    let cp = u32::from(c);
    if (HANGUL_S_BASE..HANGUL_S_BASE + HANGUL_S_COUNT).contains(&cp) {
        let s = cp - HANGUL_S_BASE;
        let parts = [
            HANGUL_L_BASE + s / HANGUL_N_COUNT,
            HANGUL_V_BASE + (s % HANGUL_N_COUNT) / HANGUL_T_COUNT,
            HANGUL_T_BASE + s % HANGUL_T_COUNT,
        ];
        let take = if s.is_multiple_of(HANGUL_T_COUNT) {
            2
        } else {
            3
        };
        out.extend(parts.iter().take(take).filter_map(|&p| char::from_u32(p)));
        return;
    }
    match tables::DECOMP.binary_search_by_key(&cp, |&(k, _)| k) {
        Ok(i) => {
            if let Some(&(_, parts)) = tables::DECOMP.get(i) {
                for &p in parts {
                    if let Some(pc) = char::from_u32(p) {
                        decompose_into(pc, out);
                    }
                }
            }
        }
        Err(_) => out.push(c),
    }
}

fn compose_pair(a: char, b: char) -> Option<char> {
    let (a, b) = (u32::from(a), u32::from(b));
    // Hangul LV and LVT.
    if (HANGUL_L_BASE..HANGUL_L_BASE + HANGUL_L_COUNT).contains(&a)
        && (HANGUL_V_BASE..HANGUL_V_BASE + HANGUL_V_COUNT).contains(&b)
    {
        let l = a - HANGUL_L_BASE;
        let v = b - HANGUL_V_BASE;
        return char::from_u32(HANGUL_S_BASE + (l * HANGUL_V_COUNT + v) * HANGUL_T_COUNT);
    }
    if (HANGUL_S_BASE..HANGUL_S_BASE + HANGUL_S_COUNT).contains(&a)
        && (a - HANGUL_S_BASE).is_multiple_of(HANGUL_T_COUNT)
        && (HANGUL_T_BASE + 1..HANGUL_T_BASE + HANGUL_T_COUNT).contains(&b)
    {
        return char::from_u32(a + (b - HANGUL_T_BASE));
    }
    tables::COMPOSE
        .binary_search_by(|&(x, y, _)| (x, y).cmp(&(a, b)))
        .ok()
        .and_then(|i| tables::COMPOSE.get(i))
        .and_then(|&(_, _, c)| char::from_u32(c))
}

/// Unicode NFC normalization.
#[must_use]
pub fn nfc(s: &str) -> String {
    if s.is_ascii() {
        return s.to_owned();
    }
    let mut chars = Vec::with_capacity(s.len());
    for c in s.chars() {
        decompose_into(c, &mut chars);
    }
    // Canonical ordering: stable sort of each run of non-starters by combining class.
    let mut i = 0;
    while i < chars.len() {
        if chars.get(i).is_some_and(|&c| combining_class(c) != 0) {
            let start = i;
            while chars.get(i).is_some_and(|&c| combining_class(c) != 0) {
                i += 1;
            }
            if let Some(run) = chars.get_mut(start..i) {
                run.sort_by_key(|&c| combining_class(c));
            }
        } else {
            i += 1;
        }
    }
    // Canonical composition.
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut starter: Option<usize> = None;
    let mut last_class: i16 = -1;
    for c in chars {
        let class = combining_class(c);
        if let Some(si) = starter {
            let blocked = last_class != -1 && last_class >= i16::from(class);
            if !blocked
                && let Some(&base) = out.get(si)
                && let Some(composed) = compose_pair(base, c)
            {
                if let Some(slot) = out.get_mut(si) {
                    *slot = composed;
                }
                continue;
            }
        }
        if class == 0 {
            starter = Some(out.len());
            last_class = -1;
        } else {
            last_class = i16::from(class);
        }
        out.push(c);
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories() {
        assert!(is_other_symbol('\u{1f600}'));
        assert!(!is_other_symbol('a'));
        assert!(is_control_or_format('\u{200b}'));
        assert!(is_control_or_format('\n'));
        assert!(!is_control_or_format('\u{2028}'));
        assert!(is_zwnj_script_letter('\u{0628}'));
        assert!(!is_zwnj_script_letter('a'));
        assert!(is_space('\u{1c}'));
        assert!(is_space('\u{85}'));
        assert!(!is_space('\u{200b}'));
        assert!(is_digit('\u{b2}'));
        assert!(is_word('_'));
        assert!(is_word('\u{b2}'));
        assert!(!is_word('-'));
        assert_eq!(decimal_value('\u{0663}'), Some(3));
        assert_eq!(decimal_value('9'), Some(9));
        assert_eq!(decimal_value('\u{b2}'), None);
        assert!(is_icase_ascii_letter('\u{212a}'));
        assert!(!is_icase_ascii_letter('\u{e9}'));
        assert_eq!(UNICODE_VERSION, "15.1.0");
    }

    #[test]
    fn case_mappings() {
        assert_eq!(lower("ÀБΣ"), "àбς");
        assert_eq!(lower("Σ"), "σ");
        assert_eq!(lower("ΑΣ Α"), "ας α");
        assert_eq!(lower("ΑΣΑ"), "ασα");
        assert_eq!(lower("İ"), "i\u{307}");
        assert_eq!(upper("straße"), "STRASSE");
        assert_eq!(casefold("Straße"), "strasse");
        assert_eq!(casefold("ΣΑΣ"), "σασ");
    }

    #[test]
    fn nfc_compose() {
        assert_eq!(nfc("e\u{301}"), "\u{e9}");
        assert_eq!(nfc("\u{1100}\u{1161}\u{11a8}"), "\u{ac01}");
        assert_eq!(nfc("\u{ac01}"), "\u{ac01}");
        assert_eq!(nfc("a\u{323}\u{302}"), "\u{1ead}");
        assert_eq!(nfc("\u{212b}"), "\u{c5}");
        assert_eq!(nfc("и\u{306}"), "й");
        assert_eq!(nfc("abc"), "abc");
    }
}
