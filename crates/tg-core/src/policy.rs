//! Chat allowlist, blocklist, forum-topic limits and the read-status list.
//!
//! - `TELEGRAM_ALLOWED_CHAT_IDS` limits every operation to the listed chats. An entry is a
//!   marked ID (kept exactly as written: allowing channel `-100123` never allows user `123`), a
//!   username, or `<chat>:<topic>` to allow only some forum topics of a chat.
//! - `TELEGRAM_BLOCKED_CHAT_IDS` refuses every tool call that names one of the listed chats,
//!   reads and writes alike, before any request is sent.
//! - `TELEGRAM_READ_STATUS_CHAT_IDS` gates the read-status tools.
//!
//! Matching compares marked IDs and usernames only, never an entity's bare `id`.

use std::collections::BTreeSet;
use std::fmt;

use hashbrown::HashSet;

use crate::ids::Entity;
use crate::strconv::{self, WideInt};

/// The parameters that name a chat a tool reads or changes (`peer`: whose stories a story
/// tool reads or changes). `user_id` is deliberately absent: it names a member acted on
/// inside an already checked chat.
pub const CHAT_PARAM_NAMES: [&str; 7] = [
    "chat_id",
    "from_chat_id",
    "to_chat_id",
    "channel",
    "contact_id",
    "group_id",
    "peer",
];

/// Whether a parameter name is one of [`CHAT_PARAM_NAMES`].
#[must_use]
pub fn is_chat_param(name: &str) -> bool {
    CHAT_PARAM_NAMES.contains(&name)
}

/// Parameters that name a user or a chat a tool acts on besides [`CHAT_PARAM_NAMES`]: members,
/// invitees, lists of chats, the identity a message is sent as. Only the blocklist applies to
/// them (a member of an allowed group need not be on the allowlist).
pub const PEER_PARAM_NAMES: [&str; 12] = [
    "user_id",
    "user_ids",
    "chat_ids",
    "send_as",
    "username",
    "bot_username",
    "allow_users",
    "disallow_users",
    "community",
    "from_user",
    "admin_id",
    "personal_channel",
];

/// Whether the blocklist applies to a parameter: one of [`CHAT_PARAM_NAMES`] or
/// [`PEER_PARAM_NAMES`].
#[must_use]
pub fn is_blocklist_param(name: &str) -> bool {
    is_chat_param(name) || PEER_PARAM_NAMES.contains(&name)
}

/// The refusal for a tool call that names a blocklisted chat.
#[must_use]
pub fn blocked_message(chat: &dyn fmt::Display) -> String {
    format!("Access to chat '{chat}' is restricted by privacy policy (TELEGRAM_BLOCKED_CHAT_IDS).")
}

type FoldSet<T> = HashSet<T, foldhash::fast::RandomState>;

/// One allowlist or blocklist entry as it is matched.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChatKey {
    /// A marked ID of any size; one outside `i64` matches nothing.
    Id(WideInt),
    /// A lowercased username without `@`.
    Name(String),
}

impl ChatKey {
    /// The key for a marked ID.
    #[must_use]
    pub fn id(id: i64) -> Self {
        Self::Id(WideInt::Small(id))
    }

    /// A numeric token (`-?\d+`, any script's digits) is an ID; anything else is the token
    /// with leading `@`s removed, then trimmed and lowercased, or `None` when that is empty.
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        if strconv::is_signed_re_digits(token) {
            return Some(numeric_key(token));
        }
        let clean = strconv::lower(strconv::strip(token.trim_start_matches('@')));
        (!clean.is_empty()).then_some(Self::Name(clean))
    }
}

/// The ID key for a token already known to be `-?\d+`. A token longer than
/// [`strconv::INT_MAX_STR_DIGITS`] digits does not parse and becomes a key that matches
/// nothing.
fn numeric_key(token: &str) -> ChatKey {
    match strconv::parse_int(token) {
        Some(v) => ChatKey::Id(v),
        None => ChatKey::Name(token.to_owned()),
    }
}

/// A chat identifier as a tool received it (after `validate_id`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatIdent<'a> {
    /// An integer ID.
    Int(i64),
    /// A username, link, phone or free text.
    Str(&'a str),
}

impl fmt::Display for ChatIdent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(v) => write!(f, "{v}"),
            Self::Str(s) => f.write_str(s),
        }
    }
}

/// Whether the current tool call reads or writes. Both are refused for blocklisted chats; the
/// allowlist applies to both too. Tools still say which one they do, so that a check can tell
/// a reading call from a writing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PolicyAction {
    /// Read context. The default.
    #[default]
    Read,
    /// Write context.
    Write,
}

/// Splits a `<chat>:<topic>` entry. The whole token must match
/// `(?P<chat>-?\d+|@?[A-Za-z0-9_]+)\s*:\s*(?P<topic>[1-9]\d*)`.
fn split_topic_entry(token: &str) -> Option<(&str, WideInt)> {
    let (left, right) = token.split_once(':')?;
    let chat = strconv::rstrip(left);
    let topic = strconv::lstrip(right);
    let chat_ok = strconv::is_signed_re_digits(chat) || {
        let bare = chat.strip_prefix('@').unwrap_or(chat);
        !bare.is_empty() && bare.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    // `\s*` only skips whitespace, so `chat` cannot start with any.
    if !chat_ok || chat.len() != chat.trim_start_matches(strconv::is_space).len() {
        return None;
    }
    let mut topic_chars = topic.chars();
    let first_ok = topic_chars.next().is_some_and(|c| ('1'..='9').contains(&c));
    if !first_ok || !topic_chars.all(strconv::is_re_digit) {
        return None;
    }
    let topic = strconv::parse_int(topic)?;
    Some((chat, topic))
}

/// Comma tokens of a list value, stripped, blanks dropped (`None` when the value is blank).
fn tokens(raw: &str) -> Option<Vec<&str>> {
    let raw = strconv::strip(raw);
    if raw.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = raw
        .split(',')
        .map(strconv::strip)
        .filter(|t| !t.is_empty())
        .collect();
    (!tokens.is_empty()).then_some(tokens)
}

/// Result of parsing a chat list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedChatList {
    /// The entries, `None` when the list is disabled (unset, blank or nothing usable).
    pub keys: Option<FoldSet<ChatKey>>,
    /// Whether a malformed `chat:topic` entry was seen (only with `allow_topics`).
    pub malformed_topic: bool,
}

/// Parses a comma-separated chat list. With `allow_topics`, a `<chat>:<topic>` entry counts
/// as its chat, and any other entry containing `:` sets
/// [`ParsedChatList::malformed_topic`].
#[must_use]
pub fn parse_chat_list(raw: Option<&str>, allow_topics: bool) -> ParsedChatList {
    let mut out = ParsedChatList::default();
    let Some(tokens) = raw.and_then(tokens) else {
        return out;
    };
    let mut keys = FoldSet::default();
    for token in tokens {
        let mut token = token;
        if allow_topics {
            match split_topic_entry(token) {
                Some((chat, _)) => token = chat,
                None if token.contains(':') => out.malformed_topic = true,
                None => {}
            }
        }
        if strconv::is_signed_re_digits(token) {
            keys.insert(numeric_key(token));
            continue;
        }
        let clean = strconv::lower(strconv::strip(token.trim_start_matches('@')));
        if !clean.is_empty() {
            keys.insert(ChatKey::Name(clean));
        }
    }
    if !keys.is_empty() {
        out.keys = Some(keys);
    }
    out
}

/// Forum-topic limits from the `<chat>:<topic>` entries of the allowlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopicLimits {
    by_chat: hashbrown::HashMap<ChatKey, BTreeSet<WideInt>, foldhash::fast::RandomState>,
    whole: FoldSet<ChatKey>,
}

impl TopicLimits {
    /// Reads the `<chat>:<topic>` entries of an allowlist value; other entries list a chat
    /// whole.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        let mut out = Self::default();
        for token in raw.unwrap_or("").split(',') {
            let token = strconv::strip(token);
            if token.is_empty() {
                continue;
            }
            let (chat, topic) = match split_topic_entry(token) {
                Some((chat, topic)) => (chat, Some(topic)),
                None => (token, None),
            };
            let Some(key) = ChatKey::from_token(chat) else {
                continue;
            };
            match topic {
                None => {
                    out.whole.insert(key);
                }
                Some(topic) => {
                    out.by_chat.entry(key).or_default().insert(topic);
                }
            }
        }
        out
    }

    /// Whether any chat is limited to specific topics.
    #[must_use]
    pub fn enabled(&self) -> bool {
        !self.by_chat.is_empty()
    }

    /// Whether some limited or whole entry names a username, so only
    /// the resolved entity can tell whether a numeric ID is limited.
    #[must_use]
    pub fn need_entity(&self) -> bool {
        self.enabled()
            && self
                .by_chat
                .keys()
                .chain(self.whole.iter())
                .any(|k| matches!(k, ChatKey::Name(_)))
    }

    /// The topics a chat is limited to,
    /// `None` when it is not limited (listed whole, or not listed at all).
    #[must_use]
    pub fn allowed_topics(
        &self,
        ident: Option<ChatIdent<'_>>,
        entity: Option<&Entity>,
    ) -> Option<BTreeSet<WideInt>> {
        if !self.enabled() {
            return None;
        }
        let mut keys: Vec<ChatKey> = Vec::new();
        match ident {
            Some(ChatIdent::Int(v)) => keys.push(ChatKey::id(v)),
            Some(ChatIdent::Str(s)) => keys.extend(ChatKey::from_token(strconv::strip(s))),
            None => {}
        }
        if let Some(entity) = entity {
            keys.push(ChatKey::id(entity.marked_id()));
            if let Some(username) = entity.username.as_deref().filter(|u| !u.is_empty()) {
                keys.push(ChatKey::Name(strconv::lower(
                    username.trim_start_matches('@'),
                )));
            }
        }
        if keys.iter().any(|k| self.whole.contains(k)) {
            return None;
        }
        let mut union: Option<BTreeSet<WideInt>> = None;
        for key in &keys {
            if let Some(topics) = self.by_chat.get(key) {
                union
                    .get_or_insert_with(BTreeSet::new)
                    .extend(topics.iter().cloned());
            }
        }
        union
    }
}

/// The topics in ascending order, joined with `", "`.
#[must_use]
pub fn topic_ids_text(topics: &BTreeSet<WideInt>) -> String {
    topics
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether a topic id is in a set returned by [`TopicLimits::allowed_topics`].
#[must_use]
pub fn topic_allowed(topics: &BTreeSet<WideInt>, topic_id: i64) -> bool {
    topics.contains(&WideInt::Small(topic_id))
}

/// Refusal for a tool that cannot keep to the forum topics a chat is limited to.
#[must_use]
pub fn topic_limited_tool_message(
    chat: &dyn fmt::Display,
    topics: &BTreeSet<WideInt>,
    tool_name: &str,
) -> String {
    format!(
        "Access to chat '{chat}' is restricted by privacy policy (TELEGRAM_ALLOWED_CHAT_IDS): \
         only forum topic(s) {} are allowed, and {tool_name} cannot be limited to a topic.",
        topic_ids_text(topics)
    )
}

/// Refusal for a message or topic outside the forum topics a chat is limited to.
#[must_use]
pub fn topic_outside_message(
    chat: &dyn fmt::Display,
    topics: &BTreeSet<WideInt>,
    subject: &str,
) -> String {
    format!(
        "{subject} in chat '{chat}' is restricted by privacy policy (TELEGRAM_ALLOWED_CHAT_IDS): \
         only forum topic(s) {} are allowed.",
        topic_ids_text(topics)
    )
}

/// `TELEGRAM_READ_STATUS_CHAT_IDS` as configured.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReadStatusList {
    /// Unset: no restriction.
    #[default]
    Unrestricted,
    /// Some entry is not a marked numeric ID.
    Malformed,
    /// Some ID is 0 or outside the `i64` range.
    InvalidId,
    /// The listed chats.
    Allowed(FoldSet<i64>),
}

impl ReadStatusList {
    /// Parses the raw variable (`None` when unset). Every comma entry counts, blanks included,
    /// so an empty value disables the read-status tools.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::Unrestricted;
        };
        let entries: Vec<&str> = raw.split(',').map(strconv::strip).collect();
        let well_formed = entries.iter().all(|e| {
            let digits = e.strip_prefix('-').unwrap_or(e);
            (1..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        });
        if !well_formed {
            return Self::Malformed;
        }
        let mut ids = FoldSet::default();
        for entry in entries {
            match entry.parse::<i64>() {
                Ok(v) if v != 0 => {
                    ids.insert(v);
                }
                _ => return Self::InvalidId,
            }
        }
        Self::Allowed(ids)
    }

    /// The refusal text for `chat_id`, or `None` when read status is allowed for it.
    #[must_use]
    pub fn error_for(&self, chat_id: i64) -> Option<&'static str> {
        match self {
            Self::Unrestricted => None,
            Self::Malformed => {
                Some("TELEGRAM_READ_STATUS_CHAT_IDS must contain marked numeric chat IDs.")
            }
            Self::InvalidId => Some("TELEGRAM_READ_STATUS_CHAT_IDS contains an invalid chat ID."),
            Self::Allowed(ids) if ids.contains(&chat_id) => None,
            Self::Allowed(_) => Some("Read status is restricted by TELEGRAM_READ_STATUS_CHAT_IDS."),
        }
    }
}

/// The chat access configuration, built once from the environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatPolicy {
    allowed: Option<FoldSet<ChatKey>>,
    blocked: FoldSet<ChatKey>,
    topics: TopicLimits,
    read_status: ReadStatusList,
}

impl ChatPolicy {
    /// Builds the policy from the raw values of `TELEGRAM_ALLOWED_CHAT_IDS`,
    /// `TELEGRAM_BLOCKED_CHAT_IDS` and `TELEGRAM_READ_STATUS_CHAT_IDS` (`None` = unset).
    ///
    /// A malformed `chat:topic` allowlist entry is logged once, here.
    #[must_use]
    pub fn new(allowed: Option<&str>, blocked: Option<&str>, read_status: Option<&str>) -> Self {
        let parsed_allowed = parse_chat_list(allowed, true);
        // Constant text on purpose: log lines never carry identifiers.
        if parsed_allowed.malformed_topic {
            tracing::error!(
                "TELEGRAM_ALLOWED_CHAT_IDS has a chat:topic entry whose topic is not a positive \
                 integer; it matches no chat, and while the allowlist is enabled that entry \
                 allows nothing"
            );
        }
        // The blocklist never reads `chat:topic`: `x:5` there is a username that blocks nothing.
        let blocked = parse_chat_list(blocked, false).keys.unwrap_or_default();
        Self {
            allowed: parsed_allowed.keys,
            blocked,
            topics: TopicLimits::parse(allowed),
            read_status: ReadStatusList::parse(read_status),
        }
    }

    /// Whether the allowlist is set and has entries.
    #[must_use]
    pub fn allowlist_enabled(&self) -> bool {
        self.allowed.is_some()
    }

    /// Whether the blocklist has entries.
    #[must_use]
    pub fn blocklist_enabled(&self) -> bool {
        !self.blocked.is_empty()
    }

    /// Whether the blocklist names any chat by username.
    #[must_use]
    pub fn blocklist_has_names(&self) -> bool {
        self.blocked.iter().any(|k| matches!(k, ChatKey::Name(_)))
    }

    /// Whether any chat policy is active (`validate_id` only binds targets then).
    #[must_use]
    pub fn has_chat_policy(&self) -> bool {
        self.allowlist_enabled() || self.blocklist_enabled()
    }

    /// The forum-topic limits.
    #[must_use]
    pub fn topics(&self) -> &TopicLimits {
        &self.topics
    }

    /// The read-status list.
    #[must_use]
    pub fn read_status(&self) -> &ReadStatusList {
        &self.read_status
    }

    /// See [`ReadStatusList::error_for`].
    #[must_use]
    pub fn read_status_error(&self, chat_id: i64) -> Option<&'static str> {
        self.read_status.error_for(chat_id)
    }

    /// Whether the identifier, the entity's marked ID or its username is blocklisted.
    #[must_use]
    pub fn is_blocked(&self, ident: Option<ChatIdent<'_>>, entity: Option<&Entity>) -> bool {
        if self.blocked.is_empty() {
            return false;
        }
        if let Some(ident) = ident {
            let key = match ident {
                ChatIdent::Int(v) => ChatKey::id(v),
                ChatIdent::Str(s) => {
                    let s = strconv::strip(s);
                    if strconv::is_signed_re_digits(s) {
                        numeric_key(s)
                    } else {
                        ChatKey::Name(strconv::lower(s.trim_start_matches('@')))
                    }
                }
            };
            if self.blocked.contains(&key) {
                return true;
            }
        }
        if let Some(entity) = entity {
            if self.blocked.contains(&ChatKey::id(entity.marked_id())) {
                return true;
            }
            if let Some(username) = entity.username.as_deref().filter(|u| !u.is_empty())
                && self.blocked.contains(&ChatKey::Name(strconv::lower(
                    username.trim_start_matches('@'),
                )))
            {
                return true;
            }
        }
        false
    }

    /// Whether the chat may be used: blocklisted chats are refused whatever the action, and
    /// with an allowlist the identifier, marked ID or username must be on it.
    #[must_use]
    pub fn is_allowed(
        &self,
        ident: Option<ChatIdent<'_>>,
        entity: Option<&Entity>,
        _action: PolicyAction,
    ) -> bool {
        if self.is_blocked(ident, entity) {
            return false;
        }
        let Some(allowed) = &self.allowed else {
            return true;
        };
        match ident {
            Some(ChatIdent::Int(v)) => {
                if allowed.contains(&ChatKey::id(v)) {
                    return true;
                }
            }
            Some(ChatIdent::Str(s)) => {
                let s = strconv::strip(s);
                if strconv::is_signed_re_digits(s) {
                    if allowed.contains(&numeric_key(s)) {
                        return true;
                    }
                } else {
                    let clean = strconv::lower(strconv::strip(s.trim_start_matches('@')));
                    if !clean.is_empty() && allowed.contains(&ChatKey::Name(clean)) {
                        return true;
                    }
                }
            }
            None => {}
        }
        if let Some(entity) = entity {
            if allowed.contains(&ChatKey::id(entity.marked_id())) {
                return true;
            }
            // The entity username is lowercased here without stripping `@`.
            if let Some(username) = entity.username.as_deref().filter(|u| !u.is_empty())
                && allowed.contains(&ChatKey::Name(strconv::lower(username)))
            {
                return true;
            }
        }
        false
    }

    /// The refusal text for a chat, or `None` when access is allowed.
    #[must_use]
    pub fn check_access(
        &self,
        ident: Option<ChatIdent<'_>>,
        entity: Option<&Entity>,
        action: PolicyAction,
    ) -> Option<String> {
        let shown = DisplayIdent(ident);
        if self.is_blocked(ident, entity) {
            return Some(blocked_message(&shown));
        }
        if !self.is_allowed(ident, entity, action) {
            return Some(format!(
                "Access to chat '{shown}' is restricted by privacy policy \
                 (TELEGRAM_ALLOWED_CHAT_IDS)."
            ));
        }
        None
    }

    /// See [`TopicLimits::allowed_topics`].
    #[must_use]
    pub fn allowed_topics(
        &self,
        ident: Option<ChatIdent<'_>>,
        entity: Option<&Entity>,
    ) -> Option<BTreeSet<WideInt>> {
        self.topics.allowed_topics(ident, entity)
    }
}

/// Shows a missing identifier as `None` in refusal texts.
struct DisplayIdent<'a>(Option<ChatIdent<'a>>);

impl fmt::Display for DisplayIdent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(ident) => ident.fmt(f),
            None => f.write_str("None"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(keys: &[ChatKey]) -> FoldSet<ChatKey> {
        keys.iter().cloned().collect()
    }

    fn name(s: &str) -> ChatKey {
        ChatKey::Name(s.to_owned())
    }

    #[test]
    fn parse_lists() {
        assert_eq!(parse_chat_list(None, false).keys, None);
        assert_eq!(parse_chat_list(Some("  "), false).keys, None);
        assert_eq!(parse_chat_list(Some(" , ,"), false).keys, None);
        assert_eq!(parse_chat_list(Some("@"), false).keys, None);
        assert_eq!(
            parse_chat_list(Some("12345678, -100123456789,-4567,@MyChat"), false).keys,
            Some(set(&[
                ChatKey::id(12_345_678),
                ChatKey::id(-100_123_456_789),
                ChatKey::id(-4567),
                name("mychat")
            ]))
        );
        // A leading "+" is a phone number, not an ID.
        assert_eq!(
            parse_chat_list(Some("+123"), false).keys,
            Some(set(&[name("+123")]))
        );
        // Digits of other scripts are IDs.
        assert_eq!(
            parse_chat_list(Some("\u{661}\u{662}"), false).keys,
            Some(set(&[ChatKey::id(12)]))
        );
        let topics = parse_chat_list(Some("-1001:5, chat : 2,x:0"), true);
        assert_eq!(
            topics.keys,
            Some(set(&[ChatKey::id(-1001), name("chat"), name("x:0")]))
        );
        assert!(topics.malformed_topic);
        let blocked = parse_chat_list(Some("x:5"), false);
        assert_eq!(blocked.keys, Some(set(&[name("x:5")])));
        assert!(!blocked.malformed_topic);
        let huge = "9".repeat(4301);
        assert_eq!(
            parse_chat_list(Some(&huge), false).keys,
            Some(set(&[ChatKey::Name(huge.clone())]))
        );
    }

    #[test]
    fn topic_entries() {
        assert!(split_topic_entry("-100:5").is_some());
        assert!(split_topic_entry("@a_b : 12").is_some());
        assert!(split_topic_entry("123abc:5").is_some());
        assert!(split_topic_entry("x:0").is_none());
        assert!(split_topic_entry("x:-1").is_none());
        assert!(split_topic_entry("-abc:5").is_none());
        assert!(split_topic_entry("a:1:2").is_none());
        assert!(split_topic_entry("a.b:1").is_none());
        assert!(split_topic_entry("x:1\u{663}").is_some());
        assert!(split_topic_entry(":1").is_none());
    }

    #[test]
    fn topic_limits() {
        let limits = TopicLimits::parse(Some("-1001:5,-1001:7, @Forum:1, -1002, other:3, other"));
        assert!(limits.enabled());
        assert!(limits.need_entity());
        let topics = limits
            .allowed_topics(Some(ChatIdent::Int(-1001)), None)
            .unwrap();
        assert_eq!(topic_ids_text(&topics), "5, 7");
        assert!(topic_allowed(&topics, 7));
        assert!(!topic_allowed(&topics, 1));
        assert_eq!(
            limits.allowed_topics(Some(ChatIdent::Int(-1002)), None),
            None
        );
        assert_eq!(
            limits.allowed_topics(Some(ChatIdent::Str("other")), None),
            None
        );
        let forum = Entity::channel(5, "f", true).with_username("Forum");
        let t = limits
            .allowed_topics(Some(ChatIdent::Int(-1_000_000_000_005)), Some(&forum))
            .unwrap();
        assert_eq!(topic_ids_text(&t), "1");
        assert_eq!(
            topic_limited_tool_message(&ChatIdent::Int(-1001), &topics, "get_history"),
            "Access to chat '-1001' is restricted by privacy policy (TELEGRAM_ALLOWED_CHAT_IDS): \
             only forum topic(s) 5, 7 are allowed, and get_history cannot be limited to a topic."
        );
        assert_eq!(
            topic_outside_message(&ChatIdent::Str("@forum"), &topics, "Message 9"),
            "Message 9 in chat '@forum' is restricted by privacy policy \
             (TELEGRAM_ALLOWED_CHAT_IDS): only forum topic(s) 5, 7 are allowed."
        );
        let numeric_only = TopicLimits::parse(Some("-1001:5,-1002"));
        assert!(!numeric_only.need_entity());
        assert!(!TopicLimits::parse(Some("-1002")).enabled());
        assert_eq!(TopicLimits::parse(None).allowed_topics(None, None), None);
    }

    #[test]
    fn read_status() {
        let p = |raw: Option<&str>, id| ReadStatusList::parse(raw).error_for(id);
        assert_eq!(p(None, 5), None);
        assert_eq!(p(Some("5, -100"), 5), None);
        assert_eq!(
            p(Some("5"), 6),
            Some("Read status is restricted by TELEGRAM_READ_STATUS_CHAT_IDS.")
        );
        assert_eq!(
            p(Some(""), 6),
            Some("TELEGRAM_READ_STATUS_CHAT_IDS must contain marked numeric chat IDs.")
        );
        assert_eq!(
            p(Some("5,,6"), 5),
            Some("TELEGRAM_READ_STATUS_CHAT_IDS must contain marked numeric chat IDs.")
        );
        assert_eq!(
            p(Some("0"), 5),
            Some("TELEGRAM_READ_STATUS_CHAT_IDS contains an invalid chat ID.")
        );
        assert_eq!(
            p(Some("9999999999999999999"), 5),
            Some("TELEGRAM_READ_STATUS_CHAT_IDS contains an invalid chat ID.")
        );
        assert_eq!(p(Some("-9223372036854775808"), i64::MIN), None);
        assert_eq!(
            p(Some("12345678901234567890"), 5),
            Some("TELEGRAM_READ_STATUS_CHAT_IDS must contain marked numeric chat IDs.")
        );
    }

    #[test]
    fn allow_and_block() {
        let policy = ChatPolicy::new(Some("-100123456789, @Allowed, 42"), Some("@Bad, -5"), None);
        assert!(policy.has_chat_policy());
        let read = PolicyAction::Read;
        // Channel -100123456789 never widens to user 123456789 or chat -123456789.
        assert!(policy.is_allowed(Some(ChatIdent::Int(-100_123_456_789)), None, read));
        assert!(!policy.is_allowed(Some(ChatIdent::Int(123_456_789)), None, read));
        assert!(!policy.is_allowed(Some(ChatIdent::Int(-123_456_789)), None, read));
        assert!(policy.is_allowed(Some(ChatIdent::Str(" @allowed ")), None, read));
        assert!(policy.is_allowed(Some(ChatIdent::Str("42")), None, read));
        assert!(!policy.is_allowed(Some(ChatIdent::Str("@")), None, read));
        let user = Entity::user(42, Some("x"), None);
        assert!(policy.is_allowed(None, Some(&user), read));
        // The bare id of a basic group never matches a user entry.
        assert!(!policy.is_allowed(None, Some(&Entity::chat(42, "g")), read));
        let named = Entity::channel(9, "t", false).with_username("ALLOWED");
        assert!(policy.is_allowed(Some(ChatIdent::Str("x")), Some(&named), read));
        assert_eq!(
            policy
                .check_access(Some(ChatIdent::Str("nope")), None, read)
                .as_deref(),
            Some(
                "Access to chat 'nope' is restricted by privacy policy (TELEGRAM_ALLOWED_CHAT_IDS)."
            )
        );
        // Blocked: reads and writes are both refused with the blocklist text.
        assert!(policy.is_blocked(Some(ChatIdent::Str("@BAD")), None));
        assert!(policy.is_blocked(Some(ChatIdent::Int(-5)), None));
        assert!(policy.is_blocked(Some(ChatIdent::Str(" -5 ")), None));
        assert!(policy.is_blocked(None, Some(&Entity::chat(5, "g"))));
        assert!(policy.is_blocked(
            None,
            Some(&Entity::user(1, None, None).with_username("@bad"))
        ));
        assert!(!policy.is_blocked(None, Some(&Entity::user(1, None, None))));
        assert_eq!(
            policy
                .check_access(Some(ChatIdent::Int(-5)), None, read)
                .as_deref(),
            Some(
                "Access to chat '-5' is restricted by privacy policy (TELEGRAM_BLOCKED_CHAT_IDS)."
            )
        );
        assert_eq!(
            policy
                .check_access(Some(ChatIdent::Int(-5)), None, PolicyAction::Write)
                .as_deref(),
            Some(
                "Access to chat '-5' is restricted by privacy policy (TELEGRAM_BLOCKED_CHAT_IDS)."
            )
        );
        assert!(!policy.is_allowed(Some(ChatIdent::Int(-5)), None, PolicyAction::Write));
        assert_eq!(
            policy
                .check_access(
                    None,
                    Some(&Entity::user(1, None, None).with_username("bad")),
                    PolicyAction::Write
                )
                .as_deref(),
            Some(
                "Access to chat 'None' is restricted by privacy policy (TELEGRAM_BLOCKED_CHAT_IDS)."
            )
        );
        assert_eq!(
            policy.check_access(None, None, read).as_deref(),
            Some(
                "Access to chat 'None' is restricted by privacy policy (TELEGRAM_ALLOWED_CHAT_IDS)."
            )
        );
    }

    #[test]
    fn no_policy() {
        let policy = ChatPolicy::default();
        assert!(!policy.has_chat_policy());
        assert!(policy.is_allowed(Some(ChatIdent::Int(1)), None, PolicyAction::Read));
        assert!(!policy.is_blocked(Some(ChatIdent::Int(1)), None));
        assert_eq!(
            policy.check_access(Some(ChatIdent::Int(1)), None, PolicyAction::Read),
            None
        );
        assert_eq!(policy.read_status_error(5), None);
        assert!(!policy.topics().enabled());
        assert_eq!(policy.read_status(), &ReadStatusList::Unrestricted);
        let blocked_only = ChatPolicy::new(None, Some("5"), Some("5"));
        assert!(blocked_only.blocklist_enabled());
        assert!(!blocked_only.allowlist_enabled());
        assert!(!blocked_only.is_allowed(Some(ChatIdent::Int(5)), None, PolicyAction::Write));
        assert!(!blocked_only.is_allowed(Some(ChatIdent::Int(5)), None, PolicyAction::Read));
        assert!(blocked_only.is_allowed(Some(ChatIdent::Int(6)), None, PolicyAction::Write));
        assert_eq!(
            blocked_only.check_access(Some(ChatIdent::Int(5)), None, PolicyAction::Write),
            Some(blocked_message(&5))
        );
        assert_eq!(blocked_only.read_status_error(5), None);
        assert!(is_chat_param("group_id"));
        assert!(is_chat_param("peer"));
        assert!(!is_chat_param("user_id"));
        for name in [
            "chat_id",
            "from_chat_id",
            "to_chat_id",
            "user_id",
            "user_ids",
            "send_as",
            "from_user",
        ] {
            assert!(is_blocklist_param(name), "{name}");
        }
        assert!(!is_blocklist_param("message_id"));
    }

    #[test]
    fn blocklist_names_are_detected() {
        assert!(!ChatPolicy::new(None, Some("-100123, 42"), None).blocklist_has_names());
        assert!(ChatPolicy::new(None, Some("42, @spam_channel"), None).blocklist_has_names());
        assert!(!ChatPolicy::new(Some("@friends"), None, None).blocklist_has_names());
    }
}
