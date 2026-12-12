//! Message text formatting: Markdown and HTML markup to plain text plus
//! message entities, and back.
//!
//! * [`markdown`]: `**bold**`, `__italic__`, `~~strike~~`, `` `code` ``,
//!   ```` ```pre``` ```` and `[text](url)` links.
//! * [`html`]: `<b>`, `<i>`, `<u>`, `<s>`, `<code>`, `<pre>`, `<a href>`,
//!   `<blockquote>` and `<tg-emoji emoji-id>`, with a tolerant tokenizer that
//!   never rejects malformed markup.
//! * [`sanitize_parse_mode`] and [`parse_message_text`]: choosing a parse mode
//!   by name and post-processing the entities before sending.
//!
//! All offsets and lengths are in UTF-16 code units, as Telegram expects.
//! Golden fixtures under `tests/fixtures/text/` pin the exact output.
//!
//! Edge cases:
//!
//! * an entity boundary that splits a surrogate pair (only possible with
//!   malformed entities given to `unparse`) leaves U+FFFD in place of the
//!   unpaired halves;
//! * a `<tg-emoji emoji-id>` value outside the `i64` range is rejected while
//!   parsing ([`HtmlError::EmojiIdOutOfRange`]).
//!
//! The Markdown delimiters and link syntax are fixed.
//!
//! Mentions need an `InputUser` that only the client can produce, so
//! [`parse_message_text`] returns them as [`PendingMention`]s for the caller to
//! resolve, see [`TextEntity`].

#![deny(clippy::indexing_slicing)]

mod helpers;
pub mod html;
mod html_parser;
pub mod markdown;
mod unescape;
mod unicode_tables;

#[cfg(test)]
mod tests;

use tl_api::enums::{InputUser, MessageEntity};
use tl_api::types;

use helpers::{MAX_STR_DIGITS, decimal_value};

/// Errors from [`html::parse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HtmlError {
    /// `<a href>` with no value.
    #[error("<a> tag has an href attribute without a value")]
    HrefWithoutValue,
    /// `<code class>` with no value inside `<pre>`.
    #[error("<code> tag inside <pre> has a class attribute without a value")]
    CodeClassWithoutValue,
    /// `<tg-emoji emoji-id>` with no value.
    #[error("<tg-emoji> tag has an emoji-id attribute without a value")]
    EmojiIdWithoutValue,
    /// A decimal character reference with more than 4300 digits.
    #[error("numeric character reference has too many digits")]
    NumericReferenceTooLong,
    /// A custom emoji id that does not fit in an `i64`.
    #[error("custom emoji id does not fit in 64 bits")]
    EmojiIdOutOfRange,
}

/// An unknown parse mode name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Unknown parse mode {0}")]
pub struct UnknownParseMode(pub String);

/// Errors from [`parse_message_text`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TextError {
    /// The HTML could not be parsed.
    #[error(transparent)]
    Html(#[from] HtmlError),
    /// A non-empty message parsed to empty text without entities, e.g. only
    /// whitespace.
    #[error("Failed to parse message")]
    Empty,
    /// A `tg://user?id=` link with more than 4300 digits.
    #[error("mention user id has too many digits")]
    MentionIdTooLong,
}

/// The built-in parse modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParseMode {
    /// [`markdown`]; the default for a new client.
    #[default]
    Markdown,
    /// [`html`].
    Html,
}

impl ParseMode {
    /// Parses `message` with this mode.
    ///
    /// # Errors
    ///
    /// Only HTML can fail, see [`html::parse`].
    pub fn parse(self, message: &str) -> Result<(String, Vec<MessageEntity>), HtmlError> {
        match self {
            Self::Markdown => Ok(markdown::parse(message)),
            Self::Html => html::parse(message),
        }
    }

    /// Formats `text` and its entities back into this mode's markup.
    #[must_use]
    pub fn unparse(self, text: &str, entities: &[MessageEntity]) -> String {
        match self {
            Self::Markdown => markdown::unparse(text, entities),
            Self::Html => html::unparse(text, entities),
        }
    }
}

/// Picks a parse mode by name.
///
/// `None` and `""` mean "no formatting" and give `Ok(None)`. `md` and
/// `markdown` select Markdown, `htm` and `html` select HTML, ignoring case.
/// Anything else (including `plain`, which the MCP tools map to `None`
/// themselves) is an error.
///
/// To keep the client default, do not call this;
/// use the client's configured mode, [`ParseMode::Markdown`] unless changed.
///
/// # Errors
///
/// [`UnknownParseMode`] for any other name.
pub fn sanitize_parse_mode(mode: Option<&str>) -> Result<Option<ParseMode>, UnknownParseMode> {
    let Some(mode) = mode.filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    match mode.to_lowercase().as_str() {
        "md" | "markdown" => Ok(Some(ParseMode::Markdown)),
        "htm" | "html" => Ok(Some(ParseMode::Html)),
        _ => Err(UnknownParseMode(mode.to_owned())),
    }
}

/// Who a [`PendingMention`] refers to, in the form `get_input_entity` takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionTarget {
    /// From a `tg://user?id=N` link (or a `messageEntityMentionName`).
    UserId(i64),
    /// The link itself, when it starts with `@` (a username) or `+` (a phone
    /// number), e.g. `"@durov"`.
    Reference(String),
}

/// A link that should become `inputMessageEntityMentionName` once the target
/// user has been resolved to an `InputUser`.
///
/// A mention whose user cannot be found is dropped silently. Callers resolve
/// [`target`](Self::target), then either call
/// [`into_entity`](Self::into_entity) or discard the mention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMention {
    /// Offset in UTF-16 code units.
    pub offset: i32,
    /// Length in UTF-16 code units.
    pub length: i32,
    /// The user to resolve.
    pub target: MentionTarget,
}

impl PendingMention {
    /// Builds the final entity once the user is known.
    #[must_use]
    pub fn into_entity(self, user_id: InputUser) -> MessageEntity {
        MessageEntity::InputMessageEntityMentionName(Box::new(
            types::InputMessageEntityMentionName {
                offset: self.offset,
                length: self.length,
                user_id,
            },
        ))
    }
}

/// One entity of a parsed message.
#[derive(Debug, Clone, PartialEq)]
pub enum TextEntity {
    /// Ready to send as is.
    Entity(MessageEntity),
    /// Needs the mentioned user resolved first.
    Mention(PendingMention),
}

/// Text ready for `messages.sendMessage` and friends.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FormattedText {
    /// The message without markup.
    pub text: String,
    /// Its entities, in the order the parser produced them.
    pub entities: Vec<TextEntity>,
}

/// Parses `message` with `mode`
/// (`None` sends it verbatim) and post-processes the entities the way the
/// client does before sending:
///
/// * zero-length entities are dropped;
/// * text URLs starting with `@` or `+`, or of the form `tg://user?id=N`,
///   become [`TextEntity::Mention`]. A user id too large for an `i64` can never
///   resolve, so that entity is dropped right away.
///
/// # Errors
///
/// [`TextError::Html`] when the HTML cannot be parsed, [`TextError::Empty`]
/// when a non-empty message parses to nothing, and
/// [`TextError::MentionIdTooLong`] for an absurdly long `tg://user?id=` link.
pub fn parse_message_text(
    message: &str,
    mode: Option<ParseMode>,
) -> Result<FormattedText, TextError> {
    let Some(mode) = mode else {
        return Ok(FormattedText {
            text: message.to_owned(),
            entities: Vec::new(),
        });
    };
    let (text, entities) = mode.parse(message)?;
    if !message.is_empty() && text.is_empty() && entities.is_empty() {
        return Err(TextError::Empty);
    }
    let mut out = Vec::with_capacity(entities.len());
    for entity in entities {
        match entity {
            MessageEntity::TextUrl(e) if e.length != 0 => match mention_target(&e.url)? {
                MentionLink::Target(target) => out.push(TextEntity::Mention(PendingMention {
                    offset: e.offset,
                    length: e.length,
                    target,
                })),
                MentionLink::Unresolvable => {}
                MentionLink::NotMention => out.push(TextEntity::Entity(MessageEntity::TextUrl(e))),
            },
            MessageEntity::MentionName(e) if e.length != 0 => {
                out.push(TextEntity::Mention(PendingMention {
                    offset: e.offset,
                    length: e.length,
                    target: MentionTarget::UserId(e.user_id),
                }));
            }
            other if entity_length(&other) == Some(0) => {}
            other => out.push(TextEntity::Entity(other)),
        }
    }
    Ok(FormattedText {
        text,
        entities: out,
    })
}

/// How [`parse_message_text`] treats a text URL.
enum MentionLink {
    /// An ordinary link.
    NotMention,
    /// A `tg://user?id=` link whose id does not fit in an `i64`; resolving it
    /// can only fail, so the entity is dropped.
    Unresolvable,
    Target(MentionTarget),
}

/// Classifies a text URL: one starting with `@` or `+` is a reference, one
/// starting with `tg://user?id=` and at least one decimal digit (any Unicode
/// `Nd` digit) a user id; the digits end at the first non-digit.
fn mention_target(url: &str) -> Result<MentionLink, TextError> {
    if url.starts_with('@') || url.starts_with('+') {
        return Ok(MentionLink::Target(MentionTarget::Reference(
            url.to_owned(),
        )));
    }
    let Some(rest) = url.strip_prefix("tg://user?id=") else {
        return Ok(MentionLink::NotMention);
    };
    let mut digits = 0usize;
    let mut value: Option<i64> = Some(0);
    for c in rest.chars() {
        let Some(d) = decimal_value(u32::from(c)) else {
            break;
        };
        digits += 1;
        value = value
            .and_then(|v| v.checked_mul(10))
            .and_then(|v| v.checked_add(i64::from(d)));
    }
    if digits == 0 {
        return Ok(MentionLink::NotMention);
    }
    if digits > MAX_STR_DIGITS {
        return Err(TextError::MentionIdTooLong);
    }
    Ok(value.map_or(MentionLink::Unresolvable, |id| {
        MentionLink::Target(MentionTarget::UserId(id))
    }))
}

fn entity_length(entity: &MessageEntity) -> Option<i32> {
    Some(match entity {
        MessageEntity::Bold(e) => e.length,
        MessageEntity::Italic(e) => e.length,
        MessageEntity::Code(e) => e.length,
        MessageEntity::Pre(e) => e.length,
        MessageEntity::TextUrl(e) => e.length,
        MessageEntity::Url(e) => e.length,
        MessageEntity::Email(e) => e.length,
        MessageEntity::Underline(e) => e.length,
        MessageEntity::Strike(e) => e.length,
        MessageEntity::Blockquote(e) => e.length,
        MessageEntity::CustomEmoji(e) => e.length,
        MessageEntity::MentionName(e) => e.length,
        _ => return None,
    })
}
