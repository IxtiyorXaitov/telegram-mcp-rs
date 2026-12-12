//! Sanitizing user-controlled text before it goes into a tool result.
//!
//! Telegram content (message text, names, titles, button labels) can try to steer the model
//! that reads tool results, so every such string loses control and invisible characters, gets
//! its blank-line runs collapsed and is truncated by code points. Tool results are JSON, which keeps user text inside string values; this is the
//! second line of defence inside those values.

use serde_json::{Map, Value};

use crate::{json, strconv, unicode};

/// Message bodies are bounded by the tools that read them, so they get a larger limit than the
/// generic 4096 (which used to cut long posts).
pub const MESSAGE_BODY_MAX_LENGTH: usize = 16384;

/// Default limit for [`sanitize_user_content`].
pub const DEFAULT_MAX_LENGTH: usize = 4096;

/// Default limit for [`sanitize_name`].
pub const NAME_MAX_LENGTH: usize = 256;

/// What an empty or fully stripped value becomes.
pub const EMPTY_MARKER: &str = "[empty]";

/// Appended after a truncated value.
pub const TRUNCATION_MARKER: &str = "... [truncated]";

const ZWNJ: char = '\u{200c}';
const ZWJ: char = '\u{200d}';

fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

/// A symbol that can sit next to a ZWJ inside an emoji sequence.
fn is_emoji_part(c: char) -> bool {
    unicode::is_other_symbol(c) || c == '\u{fe0f}' || ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
}

/// True for a ZWJ/ZWNJ that is part of a word or an emoji rather than a hidden character: a
/// ZWJ between two emoji parts, or either joiner between two letters of a joining script.
fn joiner_glues(chars: &[char], index: usize) -> bool {
    if index == 0 || index + 1 >= chars.len() {
        return false;
    }
    let (Some(&before), Some(&cur), Some(&after)) =
        (chars.get(index - 1), chars.get(index), chars.get(index + 1))
    else {
        return false;
    };
    if cur == ZWJ && is_emoji_part(before) && is_emoji_part(after) {
        return true;
    }
    unicode::is_zwnj_script_letter(before) && unicode::is_zwnj_script_letter(after)
}

/// Cleans one user-controlled string.
///
/// - `None` or empty input gives `"[empty]"`;
/// - drops `Cc`/`Cf` characters except `\n` and `\t`, and the invisible characters
///   (zero-width, bidi controls, line/paragraph separators), but keeps a joiner that glues an
///   emoji or a word of a joining script; with `preserve_emoji` every ZWJ and the tag
///   characters U+E0020..U+E007F are kept too;
/// - collapses three or more newlines to two and strips the ends;
/// - truncates to `max_length` code points and appends `"... [truncated]"`.
#[must_use]
pub fn sanitize_user_content(
    text: Option<&str>,
    max_length: usize,
    preserve_emoji: bool,
) -> String {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return EMPTY_MARKER.to_owned();
    };
    let chars: Vec<char> = text.chars().collect();
    let mut cleaned = String::with_capacity(text.len());
    let mut newline_run = 0usize;
    for (i, &c) in chars.iter().enumerate() {
        let keep = if (c == ZWNJ || c == ZWJ) && joiner_glues(&chars, i) {
            true
        } else if unicode::is_control_or_format(c) {
            c == '\n'
                || c == '\t'
                || (preserve_emoji && (c == ZWJ || ('\u{e0020}'..='\u{e007f}').contains(&c)))
        } else {
            !is_invisible(c)
        };
        if !keep {
            continue;
        }
        // Collapse runs of three or more newlines to two. Dropped characters do not break a
        // run, exactly like the regex applied to the cleaned string.
        if c == '\n' {
            newline_run += 1;
            if newline_run > 2 {
                continue;
            }
        } else {
            newline_run = 0;
        }
        cleaned.push(c);
    }
    let stripped = strconv::strip(&cleaned);
    if stripped.is_empty() {
        return EMPTY_MARKER.to_owned();
    }
    truncate_chars(stripped, max_length)
}

/// Cuts `text` to `max_length` code points and appends the truncation marker if it was longer.
#[must_use]
pub fn truncate_chars(text: &str, max_length: usize) -> String {
    match text.char_indices().nth(max_length) {
        Some((byte_index, _)) => {
            let mut out = String::with_capacity(byte_index + TRUNCATION_MARKER.len());
            out.push_str(text.get(..byte_index).unwrap_or(text));
            out.push_str(TRUNCATION_MARKER);
            out
        }
        None => text.to_owned(),
    }
}

/// [`sanitize_user_content`] with the default limit and no emoji preservation.
#[must_use]
pub fn sanitize(text: &str) -> String {
    sanitize_user_content(Some(text), DEFAULT_MAX_LENGTH, false)
}

/// [`sanitize_user_content`], then made single-line
/// (newlines and tabs become spaces, space runs collapse) and stripped.
///
/// The truncation marker can make the result longer than `max_length`.
#[must_use]
pub fn sanitize_name_with(text: Option<&str>, max_length: usize) -> String {
    let content = sanitize_user_content(text, max_length, false);
    let mut out = String::with_capacity(content.len());
    let mut prev_space = false;
    for c in content.chars() {
        let c = if matches!(c, '\n' | '\r' | '\t') {
            ' '
        } else {
            c
        };
        if c == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(c);
    }
    strconv::strip(&out).to_owned()
}

/// [`sanitize_name_with`] with the default 256 limit.
#[must_use]
pub fn sanitize_name(text: &str) -> String {
    sanitize_name_with(Some(text), NAME_MAX_LENGTH)
}

/// Bytes are decoded as UTF-8 with replacement, then sanitized as text (4096 limit).
#[must_use]
pub fn sanitize_bytes(data: &[u8]) -> String {
    sanitize(&String::from_utf8_lossy(data))
}

/// Every string anywhere in the value is sanitized (4096 limit); keys
/// and other scalars are left alone.
#[must_use]
pub fn sanitize_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(sanitize(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, sanitize_value(v)))
                .collect(),
        ),
        other => other,
    }
}

/// `{"results": records}` followed by the metadata keys in their order, as [`json::dumps`]
/// text. A `results` key in the metadata replaces the records but stays first.
#[must_use]
pub fn format_tool_result(records: Vec<Value>, metadata: Option<Map<String, Value>>) -> String {
    let mut payload = Map::new();
    payload.insert("results".to_owned(), Value::Array(records));
    if let Some(meta) = metadata {
        for (k, v) in meta {
            payload.insert(k, v);
        }
    }
    json::dumps_value(&Value::Object(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn basics() {
        assert_eq!(sanitize_user_content(None, 10, false), "[empty]");
        assert_eq!(sanitize(""), "[empty]");
        assert_eq!(sanitize("\u{200b}\u{200b}"), "[empty]");
        assert_eq!(sanitize("a\u{200b}b"), "ab");
        assert_eq!(sanitize("a\n\n\n\nb"), "a\n\nb");
        assert_eq!(sanitize("a\n\u{200b}\n\n b"), "a\n\n b");
        assert_eq!(sanitize("  x\t"), "x");
        assert_eq!(
            sanitize_user_content(Some("abcdef"), 3, false),
            "abc... [truncated]"
        );
        assert_eq!(sanitize_user_content(Some("abc"), 3, false), "abc");
    }

    #[test]
    fn joiners() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        assert_eq!(sanitize(family), family);
        assert_eq!(sanitize("a\u{200d}b"), "ab");
        let persian = "\u{0645}\u{06cc}\u{200c}\u{0634}\u{0648}\u{062f}";
        assert_eq!(sanitize(persian), persian);
        assert_eq!(sanitize("\u{200d}\u{1f600}"), "\u{1f600}");
        assert_eq!(
            sanitize_user_content(Some("a\u{200d}b\u{e0067}"), 100, true),
            "a\u{200d}b\u{e0067}"
        );
    }

    #[test]
    fn names() {
        assert_eq!(sanitize_name("a\n\nb\tc   d "), "a b c d");
        assert_eq!(sanitize_name(""), "[empty]");
        assert_eq!(sanitize_name_with(None, 256), "[empty]");
    }

    #[test]
    fn values_and_results() {
        let v = sanitize_value(json!({"k\u{200b}": ["a\u{200b}", 1, {"x": "\u{feff}"}]}));
        assert_eq!(v, json!({"k\u{200b}": ["a", 1, {"x": "[empty]"}]}));
        assert_eq!(sanitize_bytes(b"a\xffb"), "a\u{fffd}b");
        let mut meta = Map::new();
        meta.insert("count".into(), json!(2));
        meta.insert("results".into(), json!("x"));
        assert_eq!(
            format_tool_result(vec![json!({"a": 1})], Some(meta)),
            r#"{"results": "x", "count": 2}"#
        );
        assert_eq!(format_tool_result(vec![], None), r#"{"results": []}"#);
    }
}
