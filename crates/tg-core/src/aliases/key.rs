//! Alias keys and the "looks like a real identifier" test.

use crate::{strconv, unicode};

/// The normal form saved aliases are stored and looked up under.
///
/// NFC, stripped, leading `@` removed, lowercased, `ё` folded to `е` and whitespace runs
/// collapsed, so visually identical spellings collide on purpose.
#[must_use]
pub fn alias_key(text: &str) -> String {
    let normalized = unicode::nfc(text);
    let trimmed = strconv::strip(&normalized).trim_start_matches('@');
    let lowered = strconv::lower(trimmed).replace('ё', "е");
    strconv::collapse_whitespace(&lowered)
}

/// `^@?[a-zA-Z0-9_]{5,}$` for an already stripped value (one trailing newline is also
/// accepted, though stripping means it cannot occur).
fn matches_handle_pattern(candidate: &str) -> bool {
    let body = candidate.strip_prefix('@').unwrap_or(candidate);
    let body = body.strip_suffix('\n').unwrap_or(body);
    body.len() >= 5 && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Anything that could be a real username, phone, ID or self reference. Such values are never
/// fuzzy-matched or shadowed by an alias.
///
/// True when the stripped value starts with `+`, is digits after removing `@` and `-`, is
/// `me`/`self`, or is a username of at least five `[A-Za-z0-9_]` characters. Four-character
/// usernames therefore count as free text.
#[must_use]
pub fn is_handle_like(value: &str) -> bool {
    let candidate = strconv::strip(value);
    let bare = candidate.trim_start_matches('@');
    if candidate.starts_with('+') || strconv::is_digit_str(bare.trim_start_matches('-')) {
        return true;
    }
    let lowered = strconv::lower(bare);
    lowered == "me" || lowered == "self" || matches_handle_pattern(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(alias_key("  Пётр  Первый "), "петр первый");
        assert_eq!(alias_key("@Андрей"), "андрей");
        assert_eq!(alias_key("@@x"), "x");
        assert_eq!(alias_key("Ё"), "е");
        assert_eq!(alias_key("и\u{306}\u{a0}x"), "й x");
        assert_eq!(alias_key(""), "");
    }

    #[test]
    fn handles() {
        assert!(is_handle_like("artemis"));
        assert!(is_handle_like("@artemis"));
        assert!(is_handle_like("me"));
        assert!(is_handle_like(" SELF "));
        assert!(is_handle_like("+79990000000"));
        assert!(is_handle_like("-1001234567890"));
        assert!(is_handle_like("@-123"));
        assert!(is_handle_like("\u{b2}"));
        assert!(!is_handle_like("андрей бекендер"));
        assert!(!is_handle_like("bob"));
        assert!(!is_handle_like("@bob_"));
        assert!(!is_handle_like(""));
        assert!(!is_handle_like("@"));
        assert!(!is_handle_like("abcd-e"));
    }
}
