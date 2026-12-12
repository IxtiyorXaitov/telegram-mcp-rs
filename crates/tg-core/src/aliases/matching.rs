//! Matching free-text references against saved aliases.

use super::key::{alias_key, is_handle_like};
use super::record::{AliasRecord, Aliases};
use super::similarity;
use crate::strconv;

/// Minimum similarity ratio for two words to count as one inflected word.
const SAME_WORD_MIN_RATIO: f64 = 0.65;

/// True when two tokens are the same word, tolerating an inflected ending.
///
/// Russian inflects at the end ("андрею"/"андрей", "главному"/"главный"), so a real
/// inflection keeps a long shared stem and swaps a few trailing characters. The rule: equal
/// words match; otherwise both endings after the shared prefix are at most three characters,
/// the shared prefix is at least four characters (or the words have equal length and differ
/// only in the last one), and the similarity ratio is at least 0.65.
#[must_use]
pub fn same_word(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let len_a = a.chars().count();
    let len_b = b.chars().count();
    let shared = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    if len_a - shared > 3 || len_b - shared > 3 {
        return false;
    }
    if !(shared >= 4 || (len_a == len_b && shared + 1 == len_a)) {
        return false;
    }
    similarity::ratio(a, b) >= SAME_WORD_MIN_RATIO
}

/// True when every query token claims a distinct alias token.
///
/// Without the distinctness two query words could land on one alias word, so "андрей
/// андреев" would match a stored "андрей" and the added surname would be ignored. Kuhn's
/// augmenting-path matching; the lists hold one to three tokens.
#[must_use]
pub fn covers(query_tokens: &[&str], alias_tokens: &[&str]) -> bool {
    if query_tokens.len() > alias_tokens.len() {
        return false;
    }
    let mut taken: Vec<Option<usize>> = vec![None; alias_tokens.len()];
    query_tokens.iter().enumerate().all(|(qi, _)| {
        let mut seen = vec![false; alias_tokens.len()];
        assign(qi, query_tokens, alias_tokens, &mut taken, &mut seen)
    })
}

fn assign(
    query_index: usize,
    query_tokens: &[&str],
    alias_tokens: &[&str],
    taken: &mut [Option<usize>],
    seen: &mut [bool],
) -> bool {
    let Some(query_token) = query_tokens.get(query_index) else {
        return false;
    };
    for (index, alias_token) in alias_tokens.iter().enumerate() {
        if seen.get(index).copied().unwrap_or(true) || !same_word(query_token, alias_token) {
            continue;
        }
        if let Some(slot) = seen.get_mut(index) {
            *slot = true;
        }
        let holder = taken.get(index).copied().flatten();
        let free = match holder {
            None => true,
            Some(other) => assign(other, query_tokens, alias_tokens, taken, seen),
        };
        if free {
            if let Some(slot) = taken.get_mut(index) {
                *slot = Some(query_index);
            }
            return true;
        }
    }
    false
}

/// The saved aliases a free-text reference could mean.
///
/// An exact key wins outright. Otherwise, unless the reference is empty, looks like a real
/// identifier, or fuzzy matching is off, every alias whose words cover every query word (in
/// any order, extra alias words allowed) is returned, in file order.
#[must_use]
pub fn match_aliases<'a>(
    query: &str,
    aliases: &'a Aliases,
    fuzzy: bool,
) -> Vec<(&'a str, &'a AliasRecord)> {
    let key = alias_key(query);
    if let Some((alias, record)) = aliases.get_key_value(&key) {
        return vec![(alias.as_str(), record)];
    }
    if key.is_empty() || is_handle_like(query) || !fuzzy {
        return Vec::new();
    }
    let query_tokens: Vec<&str> = strconv::split_whitespace(&key).collect();
    aliases
        .iter()
        .filter(|(alias, _)| {
            let alias_tokens: Vec<&str> = strconv::split_whitespace(alias).collect();
            covers(&query_tokens, &alias_tokens)
        })
        .map(|(alias, record)| (alias.as_str(), record))
        .collect()
}

/// For a string identifier: the saved chat ID for an exact alias, or `None` when the
/// identifier stays as it is.
///
/// Only exact keys resolve. A fuzzy hit is a suggestion, never a recipient: "лена"/"леня"
/// have exactly the shape of an inflection pair. Values that look like a real username,
/// phone, ID or self reference are never shadowed by an alias.
#[must_use]
pub fn apply_alias(identifier: &str, aliases: &Aliases) -> Option<i64> {
    if is_handle_like(identifier) {
        return None;
    }
    aliases.get(&alias_key(identifier)).map(AliasRecord::id)
}

#[cfg(test)]
mod tests {
    use super::*;

    // An inflection of one name must match and a different person's name must not; the
    // whole safety of fuzzy matching rests on these two tables.
    const INFLECTIONS: &[(&str, &str)] = &[
        ("андрею", "андрей"),
        ("игорю", "игорь"),
        ("марии", "мария"),
        ("бекендеру", "бекендер"),
        ("контакту", "контакт"),
        ("мертвому", "мертвый"),
        ("главному", "главный"),
        ("старшему", "старший"),
        ("лена", "лене"),
        ("саша", "сашу"),
        ("иван", "ивана"),
        ("александру", "александр"),
    ];

    const DIFFERENT_PEOPLE: &[(&str, &str)] = &[
        ("артем", "артур"),
        ("макс", "марк"),
        ("ольга", "олег"),
        ("олег", "олеся"),
        ("анна", "антон"),
        ("иван", "игорь"),
        ("смирнов", "сидоров"),
        ("бекендер", "фронтендер"),
        ("дима", "дина"),
        ("инна", "инга"),
        ("вера", "вероника"),
        ("владимир", "владислав"),
        ("сергей", "сергеевич"),
    ];

    #[test]
    fn same_word_tables() {
        for (q, s) in INFLECTIONS {
            assert!(same_word(q, s), "{q} / {s}");
        }
        for (q, s) in DIFFERENT_PEOPLE {
            assert!(!same_word(q, s), "{q} / {s}");
        }
    }

    #[test]
    fn covering_needs_distinct_tokens() {
        assert!(covers(&["андрей"], &["андрей", "бекендер"]));
        assert!(!covers(&["андрей", "андреев"], &["андрей"]));
        assert!(!covers(&["андрей", "андрею"], &["андрей", "смирнов"]));
        assert!(covers(&["бекендеру", "андрею"], &["андрей", "бекендер"]));
        // The second query token takes over the first one's alias word only when the first
        // can move elsewhere.
        assert!(covers(&["лена", "лене"], &["лене", "лена"]));
        assert!(covers(&[], &[]));
    }
}
