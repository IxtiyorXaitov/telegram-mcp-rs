//! Caption formatting of the file tools and the `custom_emojis` entities of plain-text captions.

use serde_json::Value;
use tg_client::text::{ParseMode, TextEntity, parse_message_text, sanitize_parse_mode};
use tg_client::{PeerRef, ResolveError};
use tg_core::format::is_rich_parse_mode;
use tg_mcp::reprfmt;
use tl_api::{enums, types};

use crate::runtime::TgClient;

const CUSTOM_EMOJI_SHAPE: &str = r#"{"emoji": "<fallback emoji>", "id": "<document id>"}"#;

/// How a caption is turned into text and entities.
#[derive(Debug, Clone)]
pub(crate) enum CaptionFormat {
    /// The default parse mode (Markdown).
    Default,
    /// An explicit parse mode name (`None` for plain).
    Mode(Option<String>),
    /// Ready entities (`formatting_entities`), the caption is sent verbatim.
    Entities(Vec<enums::MessageEntity>),
}

fn utf16_len(chars: &[char]) -> i32 {
    i32::try_from(chars.iter().map(|c| c.len_utf16()).sum::<usize>()).unwrap_or(i32::MAX)
}

fn is_regional_indicator(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

fn is_keycap_base(text: &[char], i: usize) -> bool {
    text.get(i).is_some_and(|c| "#*0123456789".contains(*c))
        && matches!(text.get(i + 1), Some('\u{fe0f}' | '\u{20e3}'))
}

fn is_emoji_char(c: char) -> bool {
    let code = u32::from(c);
    "\u{200d}\u{fe0f}\u{2139}\u{2934}\u{2935}\u{3030}\u{303d}\u{3297}\u{3299}".contains(c)
        || (0x2190..=0x21FF).contains(&code)
        || (0x2300..=0x23FF).contains(&code)
        || (0x2460..=0x24FF).contains(&code)
        || (0x25A0..=0x27BF).contains(&code)
        || (0x2B00..=0x2BFF).contains(&code)
        || (0x1F000..=0x1FAFF).contains(&code)
}

fn looks_like_emoji(text: &[char]) -> bool {
    let Some(&first) = text.first() else {
        return false;
    };
    if first == '\u{200d}' || first == '\u{fe0f}' || ('\u{1F3FB}'..='\u{1F3FF}').contains(&first) {
        return false;
    }
    if text.last() == Some(&'\u{200d}')
        || text.iter().filter(|c| is_regional_indicator(**c)).count() % 2 == 1
    {
        return false;
    }
    if !text
        .iter()
        .enumerate()
        .any(|(i, c)| is_emoji_char(*c) || is_keycap_base(text, i))
    {
        return false;
    }
    !text.iter().enumerate().any(|(i, &c)| {
        tg_core::unicode::is_space(c)
            || (c.is_alphanumeric() && c != 'ℹ' && !is_keycap_base(text, i))
    })
}

fn extends_emoji(c: char) -> bool {
    "\u{200d}\u{fe0e}\u{fe0f}\u{20e3}".contains(c)
        || ('\u{1F3FB}'..='\u{1F3FF}').contains(&c)
        || ('\u{E0020}'..='\u{E007F}').contains(&c)
}

fn inside_longer_emoji(text: &[char], start: usize, end: usize) -> bool {
    if text.get(end).is_some_and(|c| extends_emoji(*c)) {
        return true;
    }
    if start > 0 && text.get(start - 1) == Some(&'\u{200d}') {
        return true;
    }
    if !text.get(start).is_some_and(|c| is_regional_indicator(*c)) {
        return false;
    }
    let mut run = 0;
    while start - run > 0
        && text
            .get(start - run - 1)
            .is_some_and(|c| is_regional_indicator(*c))
    {
        run += 1;
    }
    run % 2 == 1
}

fn find(text: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= text.len()).then_some(from);
    }
    (from..=text.len().saturating_sub(needle.len()))
        .find(|&i| text.get(i..i + needle.len()) == Some(needle))
}

fn standalone_occurrences(text: &[char], fallback: &[char]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut start = find(text, fallback, 0);
    while let Some(s) = start {
        let end = s + fallback.len();
        if inside_longer_emoji(text, s, end) {
            start = find(text, fallback, s + 1);
        } else {
            out.push(s);
            start = find(text, fallback, end);
        }
    }
    out
}

fn custom_emoji_id(value: &Value) -> Option<i64> {
    match value {
        Value::String(s) => {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<i64>().ok().filter(|v| *v > 0)
        }
        Value::Number(n) => n.as_i64().filter(|v| *v > 0),
        _ => None,
    }
}

/// Custom emoji entities for a plain-text caption, after checking each `{emoji, id}` entry
/// against the text.
fn plain_entities(text: &str, custom_emojis: &Value) -> Result<Vec<enums::MessageEntity>, String> {
    let Value::Array(items) = custom_emojis else {
        return Err(format!(
            "custom_emojis must be a list of {CUSTOM_EMOJI_SHAPE} entries."
        ));
    };
    let chars: Vec<char> = text.chars().collect();
    let mut spans: Vec<(types::MessageEntityCustomEmoji, String)> = Vec::new();
    for item in items {
        let shape_ok = item
            .as_object()
            .is_some_and(|m| m.len() == 2 && m.contains_key("emoji") && m.contains_key("id"));
        if !shape_ok {
            return Err(format!(
                "Each custom_emojis entry must be {CUSTOM_EMOJI_SHAPE}."
            ));
        }
        let fallback_value = item.get("emoji").unwrap_or(&Value::Null);
        let id_value = item.get("id").unwrap_or(&Value::Null);
        let fallback: Vec<char> = match fallback_value {
            Value::String(s) if looks_like_emoji(&s.chars().collect::<Vec<_>>()) => {
                s.chars().collect()
            }
            other => {
                return Err(format!(
                    "custom_emojis emoji {} must be the fallback emoji alone, without text or \
                     spaces.",
                    reprfmt::repr(other)
                ));
            }
        };
        let Some(document_id) = custom_emoji_id(id_value) else {
            return Err(format!(
                "custom_emojis id {} must be a positive 64-bit integer (an int or a string of \
                 digits).",
                reprfmt::repr(id_value)
            ));
        };
        let fallback_text: String = fallback.iter().collect();
        let starts = standalone_occurrences(&chars, &fallback);
        if starts.is_empty() {
            return Err(format!(
                "custom_emojis emoji '{fallback_text}' was not found as a standalone emoji in \
                 the message text (it may appear only inside a longer emoji such as 👍🏽)."
            ));
        }
        let label = format!("custom emoji '{fallback_text}' ({document_id})");
        for start in starts {
            spans.push((
                types::MessageEntityCustomEmoji {
                    offset: utf16_len(chars.get(..start).unwrap_or(&[])),
                    length: utf16_len(&fallback),
                    document_id,
                },
                label.clone(),
            ));
        }
    }
    spans.sort_by_key(|(e, _)| e.offset);
    for pair in spans.windows(2) {
        if let [(before, before_label), (after, after_label)] = pair
            && after.offset < before.offset + before.length
        {
            return Err(format!(
                "{before_label} and {after_label} overlap in the message text."
            ));
        }
    }
    Ok(spans
        .into_iter()
        .map(|(e, _)| enums::MessageEntity::CustomEmoji(Box::new(e)))
        .collect())
}

fn has_custom_emojis(custom_emojis: Option<&Value>) -> bool {
    match custom_emojis {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Bool(true)) => true,
    }
}

/// How a caption is formatted, from `parse_mode` and `custom_emojis`; `Err` is the error reply
/// shown to the client.
pub(crate) fn caption_format(
    caption: Option<&str>,
    parse_mode: Option<&str>,
    custom_emojis: Option<&Value>,
) -> Result<CaptionFormat, String> {
    checked_caption_format(caption, parse_mode, custom_emojis).map_err(|e| format!("Error: {e}"))
}

fn checked_caption_format(
    caption: Option<&str>,
    parse_mode: Option<&str>,
    custom_emojis: Option<&Value>,
) -> Result<CaptionFormat, String> {
    let raw_mode = parse_mode;

    let parse_mode = parse_mode.filter(|p| !p.is_empty());
    let emojis = has_custom_emojis(custom_emojis);
    if parse_mode.is_some() && emojis {
        return Err("custom_emojis needs plain-text messages (leave parse_mode unset).".into());
    }
    if let Some(mode) = parse_mode
        && is_rich_parse_mode(&mode.to_lowercase())
    {
        return Err(format!(
            "parse_mode='{mode}' is not supported for file captions. Use 'md', 'html' or \
             'plain'."
        ));
    }
    if emojis {
        let Some(caption) = caption.filter(|c| !c.is_empty()) else {
            return Err("custom_emojis needs a caption.".into());
        };
        return plain_entities(caption, custom_emojis.unwrap_or(&Value::Null))
            .map(CaptionFormat::Entities);
    }
    // Only a missing `parse_mode` means the default; an empty string means no mode.
    let Some(mode) = raw_mode else {
        return Ok(CaptionFormat::Default);
    };
    if mode.to_lowercase() == "plain" {
        Ok(CaptionFormat::Mode(None))
    } else {
        Ok(CaptionFormat::Mode(Some(mode.to_owned())))
    }
}

/// Parses the caption and resolves its mentions: the text and entities to send. Mentions that
/// cannot be resolved are dropped.
pub(crate) async fn render_caption(
    client: &TgClient,
    caption: &str,
    format: &CaptionFormat,
) -> Result<(String, Vec<enums::MessageEntity>), ResolveError> {
    let mode = match format {
        CaptionFormat::Entities(e) => return Ok((caption.to_owned(), e.clone())),
        CaptionFormat::Default => Some(ParseMode::Markdown),
        CaptionFormat::Mode(name) => sanitize_parse_mode(name.as_deref())
            .map_err(|e| ResolveError::NotFound(e.to_string()))?,
    };
    let parsed =
        parse_message_text(caption, mode).map_err(|e| ResolveError::NotFound(e.to_string()))?;
    let mut entities = Vec::with_capacity(parsed.entities.len());
    for entity in parsed.entities {
        match entity {
            TextEntity::Entity(e) => entities.push(e),
            TextEntity::Mention(m) => {
                let peer = match &m.target {
                    tg_client::text::MentionTarget::UserId(id) => PeerRef::Id(*id),
                    tg_client::text::MentionTarget::Reference(r) => PeerRef::Text(r),
                };
                if let Ok(input) = client.get_input_entity(peer).await
                    && let Some(user) = tg_client::entity::input_user_of(&input)
                {
                    entities.push(m.into_entity(user));
                }
            }
        }
    }
    Ok((parsed.text, entities))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_entities() {
        let ok = plain_entities(
            "hi 🍷 and 🍷",
            &serde_json::json!([{"emoji": "🍷", "id": "5"}]),
        );
        let Ok(entities) = ok else {
            panic!("expected entities");
        };
        assert_eq!(entities.len(), 2);
        let err = plain_entities("hi 👍🏽", &serde_json::json!([{"emoji": "👍", "id": 5}]));
        assert!(err.is_err_and(|e| e.contains("not found as a standalone emoji")));
        let err = plain_entities("x", &serde_json::json!([{"emoji": "ab", "id": 5}]));
        assert_eq!(
            err.err().as_deref(),
            Some(
                "custom_emojis emoji 'ab' must be the fallback emoji alone, without text or spaces."
            )
        );
        assert!(matches!(
            caption_format(Some("x"), Some("rich"), None),
            Err(e) if e.contains("not supported for file captions")
        ));
        assert!(matches!(
            caption_format(None, None, None),
            Ok(CaptionFormat::Default)
        ));
    }
}
