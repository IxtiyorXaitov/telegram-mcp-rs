//! Formatting helpers that turn entities and messages into the records tools return.
//!
//! Keys appear in the order they are inserted (`serde_json` preserves insertion order in this
//! workspace), and every user-controlled string goes through [`crate::sanitize`].

use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use crate::ids::{Entity, EntityKind};
use crate::sanitize::{MESSAGE_BODY_MAX_LENGTH, sanitize_name, sanitize_user_content};
use crate::time::isoformat_utc;
use crate::{json as jsonfmt, peer_text};

/// The record for a chat or user: `{"id": marked}`, then for chats and channels `name`,
/// `type` (`group` for a basic group, `channel` for everything else with a title) and
/// `username`; for users `name` (`"[empty]"` without names), `type: "user"`, `username` and
/// `phone`.
#[must_use]
pub fn format_entity(entity: &Entity) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("id".into(), json!(entity.marked_id()));
    if entity.kind.has_title() {
        out.insert(
            "name".into(),
            json!(sanitize_name(entity.title.as_deref().unwrap_or(""))),
        );
        // Only a regular basic group is a "group"; a forbidden basic group reads as a
        // channel.
        let kind = if entity.kind == EntityKind::Chat {
            "group"
        } else {
            "channel"
        };
        out.insert("type".into(), json!(kind));
        if let Some(username) = non_empty(entity.username.as_deref()) {
            out.insert("username".into(), json!(username));
        }
    } else if entity.kind == EntityKind::User {
        let parts: Vec<&str> = [entity.first_name.as_deref(), entity.last_name.as_deref()]
            .into_iter()
            .filter_map(non_empty)
            .collect();
        out.insert("name".into(), json!(sanitize_name(&parts.join(" "))));
        out.insert("type".into(), json!("user"));
        if let Some(username) = non_empty(entity.username.as_deref()) {
            out.insert("username".into(), json!(username));
        }
        if let Some(phone) = non_empty(entity.phone.as_deref()) {
            out.insert("phone".into(), json!(phone));
        }
    }
    out
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

/// First and last name joined with a space, skipping missing parts;
/// `"Deleted Account"` for a deleted user without names.
#[must_use]
pub fn person_name(first_name: Option<&str>, last_name: Option<&str>, deleted: bool) -> String {
    let name = [first_name, last_name]
        .into_iter()
        .filter_map(non_empty)
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty() && deleted {
        "Deleted Account".to_owned()
    } else {
        name
    }
}

/// Display name of a message sender (`None` = no sender): the sanitized title or full name,
/// or `"Unknown"`.
#[must_use]
pub fn sender_name(sender: Option<&Entity>) -> String {
    let Some(sender) = sender else {
        return "Unknown".to_owned();
    };
    if sender.kind.has_title()
        && let Some(title) = non_empty(sender.title.as_deref())
    {
        return sanitize_name(title);
    }
    if sender.kind == EntityKind::User {
        let full = person_name(
            sender.first_name.as_deref(),
            sender.last_name.as_deref(),
            sender.deleted,
        );
        return if full.is_empty() {
            "Unknown".to_owned()
        } else {
            sanitize_name(&full)
        };
    }
    "Unknown".to_owned()
}

/// The sender's sanitized username, when it has a non-empty one.
#[must_use]
pub fn sender_username(sender: Option<&Entity>) -> Option<String> {
    sender
        .and_then(|s| non_empty(s.username.as_deref()))
        .map(sanitize_name)
}

/// `name (@username) [id=N]`, leaving out missing parts and a zero id.
#[must_use]
pub fn sender_info(sender: Option<&Entity>, sender_id: Option<i64>) -> String {
    let mut out = sender_name(sender);
    if let Some(username) = sender_username(sender) {
        let _ = write!(out, " (@{username})");
    }
    if let Some(id) = sender_id.filter(|&id| id != 0) {
        let _ = write!(out, " [id={id}]");
    }
    out
}

/// Engagement counters of a message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Engagement<'a> {
    /// `views`.
    pub views: Option<i64>,
    /// `forwards`.
    pub forwards: Option<i64>,
    /// `reactions.results[].count` when the message has a reactions object (`None` counts
    /// are treated as 0; an object without results gives 0).
    pub reactions: Option<&'a [Option<i64>]>,
}

/// Engagement counters as an object: `views`, `forwards`, `reactions` (each only when
/// present; 0 is kept), or `None` when there are none.
#[must_use]
pub fn engagement_dict(e: &Engagement<'_>) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    if let Some(v) = e.views {
        out.insert("views".into(), json!(v));
    }
    if let Some(v) = e.forwards {
        out.insert("forwards".into(), json!(v));
    }
    if let Some(results) = e.reactions {
        let total: i64 = results.iter().map(|c| c.unwrap_or(0)).sum();
        out.insert("reactions".into(), json!(total));
    }
    (!out.is_empty()).then_some(out)
}

/// Engagement as a suffix: `" | views:10, forwards:2, reactions:3"` or `""`.
#[must_use]
pub fn engagement_info(e: &Engagement<'_>) -> String {
    let Some(map) = engagement_dict(e) else {
        return String::new();
    };
    let parts: Vec<String> = map.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    format!(" | {}", parts.join(", "))
}

/// The message fields [`format_message`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageFacts<'a> {
    /// Message id.
    pub id: i64,
    /// Unix date.
    pub date: i64,
    /// Text or caption.
    pub text: Option<&'a str>,
    /// Marked id of `from_id`, when the message has one.
    pub from_id: Option<i64>,
    /// TL constructor name of the media (`MessageMediaPhoto`, ...), when there is media.
    pub media_type: Option<&'a str>,
}

/// The record for a message: `id`, `date`, sanitized `text`, then `from_id` and
/// `has_media`/`media_type` when present.
#[must_use]
pub fn format_message(m: &MessageFacts<'_>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("id".into(), json!(m.id));
    out.insert("date".into(), json!(isoformat_utc(m.date)));
    out.insert(
        "text".into(),
        json!(sanitize_user_content(
            m.text,
            MESSAGE_BODY_MAX_LENGTH,
            false
        )),
    );
    if let Some(from_id) = m.from_id {
        out.insert("from_id".into(), json!(from_id));
    }
    if let Some(media_type) = m.media_type {
        out.insert("has_media".into(), json!(true));
        out.insert("media_type".into(), json!(media_type));
    }
    out
}

/// A message entity that carries a link or a mention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind<'a> {
    /// `MessageEntityTextUrl` with its `url`.
    TextUrl(&'a str),
    /// `MessageEntityUrl` (the text is the URL).
    Url,
    /// `MessageEntityMentionName` / `InputMessageEntityMentionName` with the user id, if it
    /// could be read.
    MentionName(Option<i64>),
}

/// A link entity with its UTF-16 position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkEntity<'a> {
    /// UTF-16 offset.
    pub offset: i64,
    /// UTF-16 length.
    pub length: i64,
    /// What the entity is.
    pub kind: LinkKind<'a>,
}

/// Links in a message: `[{text, url}]` for links and `[{text, user_id}]` for
/// mentions, deduplicated in order. Empty when the message has no text or no link entities.
///
/// The text is cut from the original message first (offsets are UTF-16) and then sanitized.
#[must_use]
pub fn link_metadata(text: Option<&str>, entities: &[LinkEntity<'_>]) -> Vec<Value> {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return Vec::new();
    };
    if entities.is_empty() {
        return Vec::new();
    }
    let mut links: Vec<Value> = Vec::new();
    for entity in entities {
        let inner = peer_text::inner_text(text, entity.offset, entity.length);
        let link_text = sanitize_user_content(Some(&inner), 256, true);
        let link = match entity.kind {
            LinkKind::MentionName(None) => continue,
            LinkKind::MentionName(Some(user_id)) => json!({"text": link_text, "user_id": user_id}),
            LinkKind::TextUrl(_) | LinkKind::Url => {
                let url = url_or(entity.kind, &inner);
                if url.is_empty() {
                    continue;
                }
                json!({
                    "text": link_text,
                    "url": sanitize_user_content(Some(url), 2048, false),
                })
            }
        };
        if !links.contains(&link) {
            links.push(link);
        }
    }
    links
}

/// The entity's own URL when it has a non-empty one, else the covered text.
fn url_or<'a>(kind: LinkKind<'a>, inner: &'a str) -> &'a str {
    match kind {
        LinkKind::TextUrl(url) if !url.is_empty() => url,
        _ => inner,
    }
}

/// [`link_metadata`] as an object to merge into a result: `{"links": [...]}` or `{}`.
#[must_use]
pub fn link_metadata_dict(text: Option<&str>, entities: &[LinkEntity<'_>]) -> Map<String, Value> {
    let links = link_metadata(text, entities);
    let mut out = Map::new();
    if !links.is_empty() {
        out.insert("links".into(), Value::Array(links));
    }
    out
}

/// Parse modes that ask for server-side rich formatting (needs Telegram Premium).
pub const RICH_PARSE_MODES: [&str; 4] = ["rich", "rich_md", "rich_markdown", "rich_html"];

/// Whether a parse mode is one of [`RICH_PARSE_MODES`].
#[must_use]
pub fn is_rich_parse_mode(mode: &str) -> bool {
    RICH_PARSE_MODES.contains(&mode)
}

/// The source format of a rich message input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RichSource {
    /// `InputRichMessageHTML` (only for `rich_html`).
    Html,
    /// `InputRichMessageMarkdown` (every other rich mode).
    Markdown,
}

/// Which rich input object to build for a parse mode.
#[must_use]
pub fn rich_source(parse_mode: &str) -> RichSource {
    if parse_mode == "rich_html" {
        RichSource::Html
    } else {
        RichSource::Markdown
    }
}

/// The structured refusal for rich sends without
/// Premium.
#[must_use]
pub fn premium_required_result(action: &str) -> String {
    let detail = format!(
        "{action} with rich formatting requires Telegram Premium on this account. Nothing was \
         sent. Reformat without rich-only blocks (tables, headings, formulas) and retry with \
         parse_mode='md' or 'html'."
    );
    jsonfmt::dumps_value(&json!({
        "sent": false,
        "reason": "telegram_premium_required",
        "detail": detail,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities() {
        let mut user = Entity::user(5, Some("Ivan"), Some("\u{200b}Petrov"));
        user.username = Some("ivan".into());
        user.phone = Some("7999".into());
        assert_eq!(
            Value::Object(format_entity(&user)),
            json!({"id": 5, "name": "Ivan Petrov", "type": "user", "username": "ivan", "phone": "7999"})
        );
        assert_eq!(
            Value::Object(format_entity(&Entity::user(5, None, None))),
            json!({"id": 5, "name": "[empty]", "type": "user"})
        );
        assert_eq!(
            Value::Object(format_entity(&Entity::chat(7, "G\nroup"))),
            json!({"id": -7, "name": "G roup", "type": "group"})
        );
        let chan = Entity::channel(7, "News", true).with_username("news");
        assert_eq!(
            Value::Object(format_entity(&chan)),
            json!({"id": -1_000_000_000_007_i64, "name": "News", "type": "channel", "username": "news"})
        );
        let forbidden = Entity {
            kind: EntityKind::ChatForbidden,
            id: 3,
            title: Some("Old".into()),
            ..Entity::default()
        };
        assert_eq!(format_entity(&forbidden)["type"], json!("channel"));
        let empty = Entity {
            kind: EntityKind::UserEmpty,
            id: 3,
            ..Entity::default()
        };
        assert_eq!(Value::Object(format_entity(&empty)), json!({"id": 3}));
    }

    #[test]
    fn senders() {
        assert_eq!(person_name(Some("A"), None, false), "A");
        assert_eq!(person_name(None, Some("B"), false), "B");
        assert_eq!(person_name(Some(""), None, true), "Deleted Account");
        assert_eq!(person_name(None, None, false), "");
        assert_eq!(sender_name(None), "Unknown");
        let mut user = Entity::user(1, Some("A\tB"), None);
        assert_eq!(sender_name(Some(&user)), "A B");
        user.username = Some("ab".into());
        assert_eq!(sender_info(Some(&user), Some(1)), "A B (@ab) [id=1]");
        assert_eq!(sender_info(Some(&user), Some(0)), "A B (@ab)");
        let nameless = Entity::user(1, None, None);
        assert_eq!(sender_name(Some(&nameless)), "Unknown");
        assert_eq!(sender_name(Some(&Entity::channel(1, "", false))), "Unknown");
        assert_eq!(sender_name(Some(&Entity::channel(1, "C", false))), "C");
        assert_eq!(sender_info(None, None), "Unknown");
        assert_eq!(sender_username(Some(&nameless)), None);
    }

    #[test]
    fn engagement() {
        let counts = [Some(2), None, Some(1)];
        let e = Engagement {
            views: Some(10),
            forwards: Some(0),
            reactions: Some(&counts),
        };
        assert_eq!(
            Value::Object(engagement_dict(&e).unwrap()),
            json!({"views": 10, "forwards": 0, "reactions": 3})
        );
        assert_eq!(engagement_info(&e), " | views:10, forwards:0, reactions:3");
        assert_eq!(engagement_dict(&Engagement::default()), None);
        assert_eq!(engagement_info(&Engagement::default()), "");
        let no_results = Engagement {
            reactions: Some(&[]),
            ..Engagement::default()
        };
        assert_eq!(engagement_info(&no_results), " | reactions:0");
    }

    #[test]
    fn messages() {
        let m = MessageFacts {
            id: 9,
            date: 1_714_953_600,
            text: None,
            from_id: Some(0),
            media_type: Some("MessageMediaPhoto"),
        };
        assert_eq!(
            jsonfmt::dumps_value(&Value::Object(format_message(&m))),
            r#"{"id": 9, "date": "2024-05-06T00:00:00+00:00", "text": "[empty]", "from_id": 0, "has_media": true, "media_type": "MessageMediaPhoto"}"#
        );
    }

    #[test]
    fn links() {
        let text = "Hi 😀 see docs and @bob";
        let entities = [
            LinkEntity {
                offset: 10,
                length: 4,
                kind: LinkKind::TextUrl("https://x.test/\u{200b}"),
            },
            LinkEntity {
                offset: 10,
                length: 4,
                kind: LinkKind::TextUrl("https://x.test/\u{200b}"),
            },
            LinkEntity {
                offset: 19,
                length: 4,
                kind: LinkKind::MentionName(Some(42)),
            },
            LinkEntity {
                offset: 0,
                length: 2,
                kind: LinkKind::MentionName(None),
            },
            LinkEntity {
                offset: 6,
                length: 3,
                kind: LinkKind::Url,
            },
            LinkEntity {
                offset: 50,
                length: 3,
                kind: LinkKind::Url,
            },
        ];
        assert_eq!(
            Value::Object(link_metadata_dict(Some(text), &entities)),
            json!({"links": [
                {"text": "docs", "url": "https://x.test/"},
                {"text": "@bob", "user_id": 42},
                {"text": "see", "url": "see"},
            ]})
        );
        assert_eq!(link_metadata(None, &entities), Vec::<Value>::new());
        assert_eq!(link_metadata(Some("x"), &[]), Vec::<Value>::new());
        assert!(link_metadata_dict(Some("x"), &[]).is_empty());
    }

    #[test]
    fn rich_and_premium() {
        assert!(is_rich_parse_mode("rich_md"));
        assert!(!is_rich_parse_mode("md"));
        assert_eq!(rich_source("rich_html"), RichSource::Html);
        assert_eq!(rich_source("rich"), RichSource::Markdown);
        assert_eq!(
            premium_required_result("Sending"),
            "{\"sent\": false, \"reason\": \"telegram_premium_required\", \"detail\": \"Sending \
             with rich formatting requires Telegram Premium on this account. Nothing was sent. \
             Reformat without rich-only blocks (tables, headings, formulas) and retry with \
             parse_mode='md' or 'html'.\"}"
        );
    }
}
