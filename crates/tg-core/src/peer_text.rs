//!
//! regex semantics: `\w`, `\d` and `\s` are Unicode-aware, `re.IGNORECASE` lets `[a-z]` match
//! the Kelvin sign and the long s, and `$` also matches before a final newline.

use crate::{strconv, unicode};

/// Result of [`parse_username`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedUsername {
    Username(String),
    /// The hash of an invite link (`t.me/+hash`, `t.me/joinchat/hash`, `tg://join?invite=`),
    /// case kept.
    Invite(String),
    /// Neither.
    Invalid,
}

/// `USERNAME_RE.match(s) or TG_JOIN_RE.match(s)`: the rest after the prefix and whether the
/// prefix makes it an invite link.
fn strip_link_prefix(s: &str) -> Option<(&str, bool)> {
    if let Some(rest) = s.strip_prefix('@') {
        return Some((rest, false));
    }
    let mut rest = s;
    if let Some(r) = rest.strip_prefix("https://") {
        rest = r;
    } else if let Some(r) = rest.strip_prefix("http://") {
        rest = r;
    }
    if let Some(r) = rest.strip_prefix("www.") {
        rest = r;
    }
    let after_host = ["telegram.me/", "telegram.dog/", "t.me/"]
        .iter()
        .find_map(|host| rest.strip_prefix(host));
    if let Some(after_host) = after_host {
        // treats `t.me/@name` as an invite hash; kept as is.
        for prefix in ["@", "+", "joinchat/"] {
            if let Some(r) = after_host.strip_prefix(prefix) {
                return Some((r, true));
            }
        }
        return Some((after_host, false));
    }
    s.strip_prefix("tg://join?invite=").map(|r| (r, true))
}

/// `VALID_USERNAME_RE = ^[a-z](?:(?!__)\w){1,30}[a-z\d]$` with `re.IGNORECASE`, used with
/// `re.match` (so a single trailing newline is allowed by `$`).
fn is_valid_username(s: &str) -> bool {
    let body = s.strip_suffix('\n').unwrap_or(s);
    let chars: Vec<char> = body.chars().collect();
    if !(3..=32).contains(&chars.len()) {
        return false;
    }
    let (Some(&first), Some(&last)) = (chars.first(), chars.last()) else {
        return false;
    };
    if !unicode::is_icase_ascii_letter(first) {
        return false;
    }
    if !(unicode::is_icase_ascii_letter(last) || strconv::is_re_digit(last)) {
        return false;
    }
    let middle = chars.get(1..chars.len() - 1).unwrap_or(&[]);
    if !middle.iter().all(|&c| unicode::is_word(c)) {
        return false;
    }
    // `(?!__)` before each middle character. The first and last characters are never `_`,
    // so this is the same as "no `__` anywhere".
    !body.contains("__")
}

#[must_use]
pub fn parse_username(username: &str) -> ParsedUsername {
    let stripped = strconv::strip(username);
    let rest = match strip_link_prefix(stripped) {
        Some((hash, true)) => return ParsedUsername::Invite(hash.to_owned()),
        Some((rest, false)) => rest.trim_end_matches('/'),
        None => stripped,
    };
    if is_valid_username(rest) {
        ParsedUsername::Username(strconv::lower(rest))
    } else {
        ParsedUsername::Invalid
    }
}

#[must_use]
pub fn parse_phone(phone: &str) -> Option<String> {
    let cleaned: String = phone
        .chars()
        .filter(|&c| !matches!(c, '+' | '(' | ')' | '-') && !strconv::is_space(c))
        .collect();
    strconv::is_digit_str(&cleaned).then_some(cleaned)
}

/// and parses as a (non-invite) username.
#[must_use]
pub fn is_username_lookup(identifier: &str) -> bool {
    let lowered = strconv::lower(identifier);
    if lowered == "me" || lowered == "self" || parse_phone(identifier).is_some() {
        return false;
    }
    matches!(parse_username(identifier), ParsedUsername::Username(_))
}

fn slice_bounds(len: usize, start: i64, stop: i64) -> (usize, usize) {
    let len_i = i64::try_from(len).unwrap_or(i64::MAX);
    let clamp = |i: i64| -> usize {
        let i = if i < 0 {
            i.saturating_add(len_i).max(0)
        } else {
            i.min(len_i)
        };
        usize::try_from(i).unwrap_or(0)
    };
    let (a, b) = (clamp(start), clamp(stop));
    (a, b.max(a))
}

/// `offset`/`length` pair.
///
/// `UnicodeDecodeError` and failed the whole tool; here the broken half becomes U+FFFD.
#[must_use]
pub fn inner_text(text: &str, offset: i64, length: i64) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let (a, b) = slice_bounds(units.len(), offset, offset.saturating_add(length));
    String::from_utf16_lossy(units.get(a..b).unwrap_or(&[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> ParsedUsername {
        ParsedUsername::Username(s.to_owned())
    }

    #[test]
    fn usernames() {
        assert_eq!(parse_username("tl"), u("tl"));
        assert_eq!(parse_username(" @"), u("tl"));
        assert_eq!(parse_username("https://t.me/the client"), u("tl"));
        assert_eq!(parse_username("t.me/tl/"), u("tl"));
        assert_eq!(parse_username("http://www.telegram.dog/abc"), u("abc"));
        assert_eq!(
            parse_username("https://t.me/+AbC"),
            ParsedUsername::Invite("AbC".into())
        );
        assert_eq!(
            parse_username("t.me/joinchat/AbC"),
            ParsedUsername::Invite("AbC".into())
        );
        assert_eq!(
            parse_username("tg://join?invite=AbC"),
            ParsedUsername::Invite("AbC".into())
        );
        assert_eq!(parse_username("ab"), ParsedUsername::Invalid);
        assert_eq!(parse_username("a__b"), ParsedUsername::Invalid);
        assert_eq!(parse_username("1abc"), ParsedUsername::Invalid);
        assert_eq!(parse_username("abc_"), ParsedUsername::Invalid);
        assert_eq!(parse_username(&"a".repeat(33)), ParsedUsername::Invalid);
        assert_eq!(parse_username(&"a".repeat(32)), u(&"a".repeat(32)));
        assert_eq!(parse_username("\u{212a}elvin"), u("kelvin"));
        assert_eq!(parse_username("abcé1"), u("abcé1"));
        assert_eq!(parse_username("t.me/abcde\n/"), u("abcde\n"));
        assert_eq!(parse_username("ab\u{663}"), u("ab\u{663}"));
    }

    #[test]
    fn phones() {
        assert_eq!(
            parse_phone("+999 66 123-45-67").as_deref(),
            Some("999661234567")
        );
        assert_eq!(
            parse_phone("(999)661234567").as_deref(),
            Some("999661234567")
        );
        assert_eq!(parse_phone("+1-800-FLOWERS"), None);
        assert_eq!(parse_phone(""), None);
        assert_eq!(parse_phone("12\u{b2}").as_deref(), Some("12\u{b2}"));
        assert_eq!(parse_phone("1\u{a0}2").as_deref(), Some("12"));
        assert!(!is_username_lookup("me"));
        assert!(!is_username_lookup("SELF"));
        assert!(!is_username_lookup("+79991234567"));
        assert!(is_username_lookup("@durov"));
        assert!(!is_username_lookup("t.me/+abc"));
        assert!(!is_username_lookup("ab"));
    }

    #[test]
    fn inner() {
        let text = "Hi 😀 there, bold!";
        assert_eq!(inner_text(text, 3, 2), "😀");
        assert_eq!(inner_text(text, 6, 5), "there");
        assert_eq!(inner_text(text, 13, 5), "bold!");
        assert_eq!(inner_text(text, 3, 1), "\u{fffd}");
        assert_eq!(inner_text(text, 100, 5), "");
        assert_eq!(inner_text(text, -5, 3), "bol");
        assert_eq!(inner_text(text, 5, -2), "");
    }
}
