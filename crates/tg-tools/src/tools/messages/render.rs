//! Message renderers shared by the read tools: the JSON record and the one-line text form of a
//! message, media labels and the forum-topic helpers.
//!
//! Convenience accessors (`photo`, `voice`, `file`, `buttons`, `forward`, ...) are computed here
//! from the raw TL message.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tg_client::{Entity, Message, PeerRef};
use tg_core::format::{Engagement, LinkEntity, LinkKind, engagement_dict, engagement_info};
use tg_core::policy::topic_outside_message;
use tg_core::sanitize::{MESSAGE_BODY_MAX_LENGTH, sanitize_name, sanitize_user_content};
use tg_core::strconv::WideInt;
use tg_core::time::isoformat_utc;
use tl_api::{enums, functions, types};

use super::rich;
use crate::app::core_entity;
use crate::runtime::TgClient;

/// The General topic of a forum.
pub(crate) const GENERAL_TOPIC_ID: i64 = 1;

/// How long a topic whose title could not be had is not asked for again.
const TOPIC_MISS: Duration = Duration::from_secs(600);
/// A title is a name: the lookup never waits out a flood wait.
const TOPIC_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Compact JSON text of a value with non-ASCII characters kept as they are.
pub(crate) fn dumps(value: &Value) -> String {
    tg_core::json::dumps_value(value)
}

/// A Telegram date as `2026-01-02 03:04:05+00:00`.
pub(crate) fn date_str(unix: i32) -> String {
    isoformat_utc(i64::from(unix)).replacen('T', " ", 1)
}

/// `TELEGRAM_LINK_DOMAIN` (default `t.me`).
pub(crate) fn link_domain() -> String {
    std::env::var("TELEGRAM_LINK_DOMAIN").unwrap_or_else(|_| "t.me".to_owned())
}

// ---------------------------------------------------------------------------------------------
// Message accessors
// ---------------------------------------------------------------------------------------------

fn media(msg: &Message) -> Option<&enums::MessageMedia> {
    msg.as_message().and_then(|m| m.media.as_ref())
}

fn action(msg: &Message) -> Option<&enums::MessageAction> {
    msg.as_service().map(|s| &s.action)
}

/// The web page of a link preview, if the message has a loaded one.
pub(crate) fn web_preview(msg: &Message) -> Option<&types::WebPage> {
    match media(msg) {
        Some(enums::MessageMedia::WebPage(w)) => match &w.webpage {
            enums::WebPage::WebPage(p) => Some(p),
            _ => None,
        },
        _ => None,
    }
}

/// Whether the message carries a photo.
fn has_photo(msg: &Message) -> bool {
    if let Some(enums::MessageMedia::Photo(p)) = media(msg) {
        return matches!(p.photo, Some(enums::Photo::Photo(_)));
    }
    if matches!(action(msg), Some(enums::MessageAction::ChatEditPhoto(_))) {
        return true;
    }
    web_preview(msg).is_some_and(|w| matches!(w.photo, Some(enums::Photo::Photo(_))))
}

/// The document attached to the message, if any.
pub(crate) fn document(msg: &Message) -> Option<&types::Document> {
    match media(msg) {
        Some(enums::MessageMedia::Document(d)) => match &d.document {
            Some(enums::Document::Document(doc)) => Some(doc),
            _ => None,
        },
        _ => match web_preview(msg).and_then(|w| w.document.as_ref()) {
            Some(enums::Document::Document(doc)) => Some(doc),
            _ => None,
        },
    }
}

/// The document when its first attribute of the given kind says yes.
fn doc_by_attr(
    msg: &Message,
    kind: impl Fn(&enums::DocumentAttribute) -> Option<bool>,
) -> Option<&types::Document> {
    let doc = document(msg)?;
    for attr in &doc.attributes {
        if let Some(ok) = kind(attr) {
            return ok.then_some(doc);
        }
    }
    None
}

fn sticker(msg: &Message) -> Option<&types::Document> {
    doc_by_attr(msg, |a| {
        matches!(a, enums::DocumentAttribute::Sticker(_)).then_some(true)
    })
}

/// Whether the message is a voice message.
pub(crate) fn is_voice(msg: &Message) -> bool {
    doc_by_attr(msg, |a| match a {
        enums::DocumentAttribute::Audio(a) => Some(a.voice),
        _ => None,
    })
    .is_some()
}

fn is_audio(msg: &Message) -> bool {
    doc_by_attr(msg, |a| match a {
        enums::DocumentAttribute::Audio(a) => Some(!a.voice),
        _ => None,
    })
    .is_some()
}

fn is_video(msg: &Message) -> bool {
    doc_by_attr(msg, |a| {
        matches!(a, enums::DocumentAttribute::Video(_)).then_some(true)
    })
    .is_some()
}

/// Whether the message is a round video note.
pub(crate) fn is_video_note(msg: &Message) -> bool {
    doc_by_attr(msg, |a| match a {
        enums::DocumentAttribute::Video(v) => Some(v.round_message),
        _ => None,
    })
    .is_some()
}

fn is_gif(msg: &Message) -> bool {
    doc_by_attr(msg, |a| {
        matches!(a, enums::DocumentAttribute::Animated).then_some(true)
    })
    .is_some()
}

/// The file name of the attached document (documents only).
fn file_name(msg: &Message) -> Option<&str> {
    if has_photo(msg) && !matches!(media(msg), Some(enums::MessageMedia::Document(_))) {
        // `msg.file` wraps the photo first; a photo has no file name.
        return None;
    }
    document(msg)?.attributes.iter().find_map(|a| match a {
        enums::DocumentAttribute::Filename(f) => Some(f.file_name.as_str()),
        _ => None,
    })
}

/// Duration in whole seconds of the attached audio or video.
pub(crate) fn voice_duration(msg: &Message) -> Option<i64> {
    if has_photo(msg) && !matches!(media(msg), Some(enums::MessageMedia::Document(_))) {
        return None;
    }
    document(msg)?.attributes.iter().find_map(|a| match a {
        enums::DocumentAttribute::Audio(a) => Some(i64::from(a.duration)),
        #[allow(clippy::cast_possible_truncation)]
        enums::DocumentAttribute::Video(v) => v.duration.is_finite().then_some(v.duration as i64),
        _ => None,
    })
}

/// Whether the message is a voice or video note.
pub(crate) fn is_transcribable(msg: &Message) -> bool {
    is_voice(msg) || is_video_note(msg)
}

/// Formats seconds as `m:ss` or `h:mm:ss`; `?:??` when unknown.
pub(crate) fn format_duration(seconds: Option<i64>) -> String {
    let Some(s) = seconds else {
        return "?:??".to_owned();
    };
    let (hours, rem) = (s.div_euclid(3600), s.rem_euclid(3600));
    let (minutes, secs) = (rem.div_euclid(60), rem.rem_euclid(60));
    if hours != 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// Duration and transcript state of a voice or video note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VoiceInfo {
    /// Duration in seconds.
    pub duration: Option<i64>,
    /// `transcript_status`.
    pub status: TranscriptStatus,
}

/// Transcript state, with the cached transcript when it is ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TranscriptStatus {
    /// Transcription is off or there is no chat id.
    Unknown,
    /// Not transcribed (yet).
    Pending,
    /// A cached transcript and the engine that made it.
    Ready { text: String, source: String },
}

/// Logs one error line, the first time the transcript cache cannot be read.
pub(crate) fn log_cache_unavailable() {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::error!(
            "The transcript cache is unavailable. Message listings will continue. \
             Set TELEGRAM_TRANSCRIPT_CACHE_DIR to a writable path to keep transcripts."
        );
    }
}

/// Duration and cached transcript state of a voice or video note; `None` for other messages.
pub(crate) fn voice_attachment_info(msg: &Message, chat_id: Option<i64>) -> Option<VoiceInfo> {
    use crate::tools::transcription::{
        Engine, Mode, cached_transcript_blocking, default_engine, transcribe_mode,
    };
    if !is_transcribable(msg) {
        return None;
    }
    let duration = voice_duration(msg);
    let Some(chat_id) = chat_id else {
        return Some(VoiceInfo {
            duration,
            status: TranscriptStatus::Unknown,
        });
    };
    // An invalid setting stopped the server at start-up; read it as the defaults then.
    if transcribe_mode().is_ok_and(|m| m == Mode::Off) {
        return Some(VoiceInfo {
            duration,
            status: TranscriptStatus::Unknown,
        });
    }
    let default_source = default_engine().unwrap_or(Engine::Groq).name();
    let cached = cached_transcript_blocking(chat_id, i64::from(msg.id()), None, default_source)
        .unwrap_or_else(|_| {
            log_cache_unavailable();
            None
        });
    let status = match cached {
        Some(c) => TranscriptStatus::Ready {
            text: c.text,
            source: c.source,
        },
        None => TranscriptStatus::Pending,
    };
    Some(VoiceInfo { duration, status })
}

/// `voice m:ss`, followed by the transcript or `transcript pending` when known.
pub(crate) fn render_voice_text(info: &VoiceInfo) -> String {
    let label = format!("voice {}", format_duration(info.duration));
    match &info.status {
        TranscriptStatus::Ready { text, source } => {
            format!("{label} | transcript ({source}, not verbatim): {text}")
        }
        TranscriptStatus::Pending => format!("{label} | transcript pending"),
        TranscriptStatus::Unknown => label,
    }
}

/// Short label of the attached media, `""` if none.
pub(crate) fn media_label(msg: &Message) -> String {
    if web_preview(msg).is_some() {
        return String::new();
    }
    if let Some(st) = sticker(msg) {
        let mut alt = String::new();
        for attr in &st.attributes {
            if let enums::DocumentAttribute::Sticker(s) = attr
                && !s.alt.is_empty()
            {
                let clean = sanitize_user_content(Some(&s.alt), 64, true);
                alt = tg_core::strconv::split_whitespace(&clean)
                    .collect::<Vec<_>>()
                    .join(" ");
                break;
            }
        }
        return tg_core::strconv::strip(&format!("sticker {alt}")).to_owned();
    }
    if has_photo(msg) {
        return "photo".into();
    }
    if is_voice(msg) {
        return "voice".into();
    }
    if is_video_note(msg) {
        return "video_note".into();
    }
    if is_video(msg) {
        return "video".into();
    }
    if is_audio(msg) {
        return "audio".into();
    }
    if is_gif(msg) {
        return "gif".into();
    }
    if document(msg).is_some() {
        return match file_name(msg).filter(|n| !n.is_empty()) {
            None => "document".into(),
            Some(name) => format!("document: {}", sanitize_name(name).replace('|', "\\|")),
        };
    }
    match media(msg) {
        Some(enums::MessageMedia::Contact(_)) => return "contact".into(),
        Some(
            enums::MessageMedia::Geo(_)
            | enums::MessageMedia::GeoLive(_)
            | enums::MessageMedia::Venue(_),
        ) => return "geo".into(),
        Some(enums::MessageMedia::Poll(_)) => return "poll".into(),
        Some(_) => return "media".into(),
        None => {}
    }
    let Some(m) = msg.as_message() else {
        return String::new();
    };
    let kinds: BTreeSet<&str> = rich::rich_message_media(m).iter().map(|r| r.kind).collect();
    match kinds.len() {
        0 => String::new(),
        1 => kinds.into_iter().next().unwrap_or_default().to_owned(),
        _ => format!("rich {}", kinds.into_iter().collect::<Vec<_>>().join(", ")),
    }
}

/// Whether the buttons of the message can be listed (it needs the input chat, and the bot of a
/// switch-inline button).
fn buttons_available(msg: &Message) -> bool {
    if msg.input_chat.is_none() {
        return false;
    }
    let Some(m) = msg.as_message() else {
        return false;
    };
    let needs_sender = match &m.reply_markup {
        Some(enums::ReplyMarkup::ReplyInlineMarkup(k)) => k.rows.iter().any(|row| {
            let enums::KeyboardInlineButtonRow::KeyboardInlineButtonRow(row) = row else {
                return false;
            };
            row.buttons.iter().any(|b| {
                let enums::KeyboardInlineButton::KeyboardInlineButton(b) = b else {
                    return false;
                };
                match &b.r#type {
                    enums::InlineButtonType::SwitchInline(s) => {
                        s.same_peer || m.via_bot_id.is_none()
                    }
                    _ => false,
                }
            })
        }),
        _ => false,
    };
    !needs_sender || msg.sender.is_some()
}

/// The non-empty button texts of the message, row by row (inline and reply keyboards).
pub(crate) fn inline_button_texts(msg: &Message) -> Vec<String> {
    let Some(m) = msg.as_message() else {
        return Vec::new();
    };
    if !buttons_available(msg) {
        return Vec::new();
    }
    let mut out = Vec::new();
    match &m.reply_markup {
        Some(enums::ReplyMarkup::ReplyInlineMarkup(k)) => {
            for row in &k.rows {
                let enums::KeyboardInlineButtonRow::KeyboardInlineButtonRow(row) = row else {
                    continue;
                };
                for b in &row.buttons {
                    let enums::KeyboardInlineButton::KeyboardInlineButton(b) = b else {
                        continue;
                    };
                    if !b.text.is_empty() {
                        out.push(b.text.clone());
                    }
                }
            }
        }
        Some(enums::ReplyMarkup::ReplyKeyboardMarkup(k)) => {
            for row in &k.rows {
                let enums::KeyboardButtonRow::KeyboardButtonRow(row) = row else {
                    continue;
                };
                for b in &row.buttons {
                    let enums::KeyboardButton::KeyboardButton(b) = b else {
                        continue;
                    };
                    if !b.text.is_empty() {
                        out.push(b.text.clone());
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn entities(msg: &Message) -> &[enums::MessageEntity] {
    msg.as_message()
        .and_then(|m| m.entities.as_deref())
        .unwrap_or(&[])
}

/// The text of a message (`msg.message`), `None` when empty.
fn message_text(msg: &Message) -> Option<&str> {
    Some(msg.text()).filter(|t| !t.is_empty())
}

/// Entity URLs plus rich-block targets, sanitized.
pub(crate) fn link_urls(msg: &Message) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in entities(msg) {
        if let enums::MessageEntity::TextUrl(t) = e
            && !t.url.is_empty()
        {
            out.push(sanitize_user_content(Some(&t.url), 2048, false));
        }
    }
    if let Some(m) = msg.as_message() {
        for u in rich::rich_message_link_urls(m) {
            let u = sanitize_user_content(Some(&u), 2048, false);
            if !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// The links in the message text with their offsets; `[]` when there are none.
pub(crate) fn link_metadata(msg: &Message) -> Vec<Value> {
    let mut list = Vec::new();
    for e in entities(msg) {
        let (offset, length, kind) = match e {
            enums::MessageEntity::TextUrl(t) => (t.offset, t.length, LinkKind::TextUrl(&t.url)),
            enums::MessageEntity::Url(t) => (t.offset, t.length, LinkKind::Url),
            enums::MessageEntity::MentionName(t) => {
                (t.offset, t.length, LinkKind::MentionName(Some(t.user_id)))
            }
            enums::MessageEntity::InputMessageEntityMentionName(t) => {
                let id = match &t.user_id {
                    enums::InputUser::InputUser(u) => Some(u.user_id),
                    enums::InputUser::FromMessage(u) => Some(u.user_id),
                    _ => None,
                };
                (t.offset, t.length, LinkKind::MentionName(id))
            }
            _ => continue,
        };
        list.push(LinkEntity {
            offset: i64::from(offset),
            length: i64::from(length),
            kind,
        });
    }
    tg_core::format::link_metadata(message_text(msg), &list)
}

/// `links: [...]` for the one-line form, or `""`.
pub(crate) fn links_line_part(msg: &Message) -> String {
    let links = link_metadata(msg);
    if links.is_empty() {
        return String::new();
    }
    format!("links: {}", dumps(&Value::Array(links)))
}

/// The TL class name of a message entity (`MessageEntityBold`, ...).
fn entity_class(e: &enums::MessageEntity) -> &'static str {
    use enums::MessageEntity as E;
    match e {
        E::Mention(_) => "MessageEntityMention",
        E::Hashtag(_) => "MessageEntityHashtag",
        E::BotCommand(_) => "MessageEntityBotCommand",
        E::Url(_) => "MessageEntityUrl",
        E::Email(_) => "MessageEntityEmail",
        E::Bold(_) => "MessageEntityBold",
        E::Italic(_) => "MessageEntityItalic",
        E::Code(_) => "MessageEntityCode",
        E::Pre(_) => "MessageEntityPre",
        E::TextUrl(_) => "MessageEntityTextUrl",
        E::MentionName(_) => "MessageEntityMentionName",
        E::InputMessageEntityMentionName(_) => "InputMessageEntityMentionName",
        E::Phone(_) => "MessageEntityPhone",
        E::Cashtag(_) => "MessageEntityCashtag",
        E::Underline(_) => "MessageEntityUnderline",
        E::Strike(_) => "MessageEntityStrike",
        E::BankCard(_) => "MessageEntityBankCard",
        E::Spoiler(_) => "MessageEntitySpoiler",
        E::CustomEmoji(_) => "MessageEntityCustomEmoji",
        E::Blockquote(_) => "MessageEntityBlockquote",
        E::FormattedDate(_) => "MessageEntityFormattedDate",
        E::DiffInsert(_) => "MessageEntityDiffInsert",
        E::DiffReplace(_) => "MessageEntityDiffReplace",
        E::DiffDelete(_) => "MessageEntityDiffDelete",
        E::TonAddress(_) => "MessageEntityTonAddress",
        _ => "MessageEntityUnknown",
    }
}

/// `re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()`.
fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, c) in name.chars().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            out.push('_');
        }
        out.push(c);
    }
    tg_core::strconv::lower(&out)
}

/// Sorted entity kinds of the message (`bold`, `text_url`, ...).
pub(crate) fn message_formatting(msg: &Message) -> Vec<String> {
    let kinds: BTreeSet<String> = entities(msg)
        .iter()
        .map(|e| {
            let name = entity_class(e);
            let name = name.strip_prefix("MessageEntity").unwrap_or(name);
            snake(if name.is_empty() { "unknown" } else { name })
        })
        .collect();
    kinds.into_iter().collect()
}

/// Unique `{emoji, id}` pairs of the custom emoji in the text, with string ids, `[]` when none.
pub(crate) fn custom_emoji_metadata(msg: &Message) -> Vec<Value> {
    let mut pairs: Vec<(i64, String)> = Vec::new();
    if let Some(text) = message_text(msg) {
        for e in entities(msg) {
            if let enums::MessageEntity::CustomEmoji(c) = e {
                let inner =
                    tg_core::peer_text::inner_text(text, i64::from(c.offset), i64::from(c.length));
                pairs.push((c.document_id, inner));
            }
        }
    }
    if let Some(m) = msg.as_message() {
        pairs.extend(rich::rich_custom_emojis(m));
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for (id, emoji) in pairs {
        let id = id.to_string();
        if seen.contains(&id) {
            continue;
        }
        out.push(json!({
            "emoji": sanitize_user_content(Some(&emoji), 64, true),
            "id": id,
        }));
        seen.push(id);
    }
    out
}

fn reply_header(msg: &Message) -> Option<&types::MessageReplyHeader> {
    let h = match &msg.raw {
        enums::Message::Message(m) => m.reply_to.as_ref(),
        enums::Message::Service(m) => m.reply_to.as_ref(),
        _ => None,
    }?;
    match h {
        enums::MessageReplyHeader::MessageReplyHeader(h) => Some(h),
        _ => None,
    }
}

/// `{text, offset?}` for a reply to part of a message.
pub(crate) fn reply_quote(msg: &Message) -> Option<Map<String, Value>> {
    let h = reply_header(msg)?;
    let text = h.quote_text.as_deref().filter(|t| !t.is_empty())?;
    let mut q = Map::new();
    q.insert(
        "text".into(),
        json!(sanitize_user_content(
            Some(text),
            MESSAGE_BODY_MAX_LENGTH,
            false
        )),
    );
    if let Some(offset) = h.quote_offset {
        q.insert("offset".into(), json!(offset));
    }
    Some(q)
}

/// The replied-to message, not a forum topic root.
pub(crate) fn message_reply_id(msg: &Message) -> Option<i32> {
    let h = reply_header(msg)?;
    let reply_id = h.reply_to_msg_id.filter(|&id| id != 0)?;
    if h.forum_topic {
        let top = h.reply_to_top_id.filter(|&id| id != 0);
        if top.is_none_or(|t| t == reply_id) {
            return None;
        }
    }
    Some(reply_id)
}

/// The forum topic a message sits in.
pub(crate) fn message_topic_id(msg: &Message, forum: bool) -> Option<i64> {
    if !forum {
        return None;
    }
    if matches!(action(msg), Some(enums::MessageAction::TopicCreate(_))) {
        return Some(i64::from(msg.id()));
    }
    if let Some(h) = reply_header(msg)
        && h.forum_topic
    {
        return h
            .reply_to_top_id
            .filter(|&id| id != 0)
            .or(h.reply_to_msg_id.filter(|&id| id != 0))
            .map(i64::from);
    }
    Some(GENERAL_TOPIC_ID)
}

/// Forum topics a read is limited to (`None`: no limit).
pub(crate) type Topics = Option<BTreeSet<WideInt>>;

/// Whether the message sits in one of the allowed topics (always true without a topic list).
pub(crate) fn in_allowed_topics(msg: &Message, topics: &Topics) -> bool {
    let Some(topics) = topics else {
        return true;
    };
    message_topic_id(msg, true).is_some_and(|t| tg_core::policy::topic_allowed(topics, t))
}

/// Drops the messages outside the allowed topics.
pub(crate) fn keep_allowed_topics(messages: Vec<Message>, topics: &Topics) -> Vec<Message> {
    if topics.is_none() {
        return messages;
    }
    messages
        .into_iter()
        .filter(|m| in_allowed_topics(m, topics))
        .collect()
}

/// Whether the entity is a forum channel.
pub(crate) fn is_forum(entity: &Entity) -> bool {
    matches!(entity, Entity::Chat(enums::Chat::Channel(c)) if c.forum)
}

/// The topic to read server-side (`reply_to`), when the only allowed topic of a forum is not
/// General.
pub(crate) fn topic_thread(entity: &Entity, topics: &Topics) -> Option<i32> {
    let topics = topics.as_ref()?;
    if !is_forum(entity) || topics.len() != 1 {
        return None;
    }
    let topic = topics.iter().next()?.as_i64()?;
    if topic == GENERAL_TOPIC_ID {
        return None;
    }
    i32::try_from(topic).ok()
}

/// The first `limit` messages of the iterator that are in the allowed topics.
///
/// # Errors
/// Request failures of the iterator.
pub(crate) async fn collect_allowed_topics(
    it: &mut tg_client::MessagesIter<'_, tg_client::TcpNetwork>,
    topics: &Topics,
    limit: usize,
) -> Result<Vec<Message>, tg_client::ResolveError> {
    let mut found = Vec::new();
    while let Some(m) = it.next().await? {
        if in_allowed_topics(&m, topics) {
            found.push(m);
            if found.len() >= limit {
                break;
            }
        }
    }
    Ok(found)
}

/// The privacy refusal for a topic outside the allowed ones.
pub(crate) fn topic_refusal(
    tool: &str,
    chat: &dyn std::fmt::Display,
    topics: &BTreeSet<WideInt>,
    subject: &str,
) -> String {
    let err = topic_outside_message(chat, topics, subject);
    tg_core::errors::privacy_refusal(tool, Some(&err))
}

/// The topics a read may return: an explicit `topic_id` wins, else the allowlist. `Err` is the
/// reply.
///
/// # Errors
/// The validation or topic refusal text.
pub(crate) fn effective_read_topics(
    tool: &str,
    chat: &dyn std::fmt::Display,
    topic_id: &Value,
    allowed: Topics,
) -> Result<Topics, String> {
    let tid = match topic_id {
        Value::Null => return Ok(allowed),
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => tg_core::strconv::parse_int(s)
            .and_then(|i| i.as_i64())
            .unwrap_or(0),
        Value::Bool(b) => i64::from(*b),
        _ => 0,
    };
    if tid <= 0 {
        return Err("Error: topic_id must be a positive integer.".into());
    }
    if let Some(allowed) = &allowed
        && !tg_core::policy::topic_allowed(allowed, tid)
    {
        return Err(topic_refusal(
            tool,
            chat,
            allowed,
            &format!("Forum topic {tid}"),
        ));
    }
    Ok(Some(BTreeSet::from([WideInt::Small(tid)])))
}

// ---------------------------------------------------------------------------------------------
// Forum topic titles
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct TopicCache {
    /// chat id -> {topic id: title}.
    titles: HashMap<i64, HashMap<i32, String>>,
    /// chat id -> {topic id: time to ask again}.
    misses: HashMap<i64, HashMap<i32, Instant>>,
    /// chat id -> newest topic edit/create service message acted on.
    actions_seen: HashMap<i64, i32>,
}

/// Process-wide, keyed by chat id only.
static TOPICS: Mutex<Option<TopicCache>> = Mutex::new(None);

fn with_cache<R>(f: impl FnOnce(&mut TopicCache) -> R) -> R {
    let mut guard = TOPICS.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(TopicCache::default))
}

/// Drops the cached titles of a chat when a newer topic create/edit service message shows up.
fn forget_topic_titles(chat_id: i64, messages: &[Message]) {
    with_cache(|c| {
        let mut newest = c.actions_seen.get(&chat_id).copied().unwrap_or(0);
        for m in messages {
            if m.id() > newest
                && matches!(
                    action(m),
                    Some(enums::MessageAction::TopicEdit(_) | enums::MessageAction::TopicCreate(_))
                )
            {
                newest = m.id();
                c.actions_seen.insert(chat_id, newest);
                c.titles.remove(&chat_id);
                c.misses.remove(&chat_id);
            }
        }
    });
}

/// `{"<id>": "<title>"}` for the topics whose title is known or could be fetched (one
/// `GetForumTopicsByID` call, 5 s at most).
pub(crate) async fn topic_titles(
    client: &TgClient,
    entity: &Entity,
    topic_ids: &BTreeSet<i64>,
) -> Map<String, Value> {
    let chat_id = entity.marked_id().unwrap_or(0);
    let ids: Vec<i32> = topic_ids
        .iter()
        .filter_map(|&i| i32::try_from(i).ok())
        .collect();
    let now = Instant::now();
    let missing: Vec<i32> = with_cache(|c| {
        let cached = c.titles.entry(chat_id).or_default().clone();
        let misses = c.misses.entry(chat_id).or_default();
        ids.iter()
            .copied()
            .filter(|i| !cached.contains_key(i) && misses.get(i).is_none_or(|&t| t <= now))
            .collect()
    });
    if !missing.is_empty() {
        let mut found: Vec<(i32, String)> = Vec::new();
        if let Some(peer) = entity.input_peer() {
            let req = functions::messages::GetForumTopicsByID {
                peer,
                topics: missing.clone(),
            };
            match tokio::time::timeout(TOPIC_LOOKUP_TIMEOUT, client.invoke(&req)).await {
                Ok(Ok(enums::messages::ForumTopics::ForumTopics(r))) => {
                    for t in &r.topics {
                        if let enums::ForumTopic::ForumTopic(t) = t {
                            found.push((t.id, sanitize_user_content(Some(&t.title), 256, false)));
                        }
                    }
                }
                Ok(_) => tracing::warn!("Could not fetch forum topic titles"),
                Err(_) => tracing::warn!("Forum topic title lookup timed out"),
            }
        }
        with_cache(|c| {
            let cached = c.titles.entry(chat_id).or_default();
            for (id, title) in found {
                cached.insert(id, title);
            }
            let known: Vec<i32> = missing
                .iter()
                .copied()
                .filter(|i| !cached.contains_key(i))
                .collect();
            let misses = c.misses.entry(chat_id).or_default();
            for i in known {
                misses.insert(i, now + TOPIC_MISS);
            }
        });
    }
    with_cache(|c| {
        let cached = c.titles.entry(chat_id).or_default();
        let mut out = Map::new();
        for i in &ids {
            if let Some(t) = cached.get(i) {
                out.insert(i.to_string(), json!(t));
            }
        }
        out
    })
}

/// The titles of the topics the messages sit in; empty outside forums.
pub(crate) async fn topics_for_messages(
    client: &TgClient,
    entity: &Entity,
    messages: &[Message],
) -> Map<String, Value> {
    if !is_forum(entity) {
        return Map::new();
    }
    forget_topic_titles(entity.marked_id().unwrap_or(0), messages);
    let ids: BTreeSet<i64> = messages
        .iter()
        .filter_map(|m| message_topic_id(m, true))
        .collect();
    topic_titles(client, entity, &ids).await
}

// ---------------------------------------------------------------------------------------------
// Forward attribution
// ---------------------------------------------------------------------------------------------

/// The users and chats forwards came from, by marked id (taken from the answer that carried
/// the messages).
pub(crate) type FwdEntities = HashMap<i64, Entity>;

fn fwd_header(msg: &Message) -> Option<&types::MessageFwdHeader> {
    match msg.as_message()?.fwd_from.as_ref()? {
        enums::MessageFwdHeader::MessageFwdHeader(h) => Some(h),
        _ => None,
    }
}

/// Looks up the origin users and chats of forwarded messages. Failures leave an origin out.
pub(crate) async fn forward_entities(client: &TgClient, messages: &[Message]) -> FwdEntities {
    let mut out = FwdEntities::new();
    for m in messages {
        let Some(from) = fwd_header(m).and_then(|h| h.from_id.as_ref()) else {
            continue;
        };
        let Some(id) = tg_client::messages::marked_peer_id(from) else {
            continue;
        };
        if out.contains_key(&id) {
            continue;
        }
        let kind = match from {
            enums::Peer::User(_) => tg_session::PeerKind::User,
            enums::Peer::Chat(_) => tg_session::PeerKind::Chat,
            _ => tg_session::PeerKind::Channel,
        };
        let bare = match from {
            enums::Peer::User(u) => u.user_id,
            enums::Peer::Chat(c) => c.chat_id,
            enums::Peer::Channel(c) => c.channel_id,
            _ => continue,
        };
        if let Ok(e) = client.get_entity(PeerRef::Peer(kind, bare)).await {
            out.insert(id, e);
        }
    }
    out
}

/// First and last name of a user; `""` for chats.
fn peer_person_name(e: &Entity) -> String {
    match e {
        Entity::User(u) => [u.first_name.as_deref(), u.last_name.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Entity::Chat(_) => String::new(),
    }
}

fn entity_title(e: &Entity) -> Option<&str> {
    match e {
        Entity::Chat(enums::Chat::Chat(c)) => Some(&c.title),
        Entity::Chat(enums::Chat::Forbidden(c)) => Some(&c.title),
        Entity::Chat(enums::Chat::Channel(c)) => Some(&c.title),
        Entity::Chat(enums::Chat::ChannelForbidden(c)) => Some(&c.title),
        _ => None,
    }
}

fn entity_username(e: &Entity) -> Option<&str> {
    match e {
        Entity::User(u) => u.username.as_deref(),
        Entity::Chat(enums::Chat::Channel(c)) => c.username.as_deref(),
        Entity::Chat(_) => None,
    }
}

fn forwarded(msg: &Message, fwd: &FwdEntities) -> Option<Value> {
    let h = fwd_header(msg)?;
    let mut f = Map::new();
    if h.date != 0 {
        f.insert("date".into(), json!(isoformat_utc(i64::from(h.date))));
    }
    if let Some(name) = h.from_name.as_deref().filter(|n| !n.is_empty()) {
        f.insert("from_name".into(), json!(sanitize_name(name)));
    }
    if let Some(from) = &h.from_id {
        let id = tg_client::messages::marked_peer_id(from);
        if matches!(from, enums::Peer::User(_)) {
            if let Some(sender) = id.and_then(|i| fwd.get(&i)) {
                let name = peer_person_name(sender);
                if !name.is_empty() {
                    f.insert("from_user".into(), json!(sanitize_name(&name)));
                }
            }
        } else {
            if let Some(chat) = id.and_then(|i| fwd.get(&i)) {
                let title = entity_title(chat)
                    .filter(|t| !t.is_empty())
                    .map_or_else(|| peer_person_name(chat), str::to_owned);
                if !title.is_empty() {
                    f.insert("from_chat".into(), json!(sanitize_name(&title)));
                }
                if let Some(u) = entity_username(chat).filter(|u| !u.is_empty()) {
                    f.insert("from_username".into(), json!(u));
                }
            }
            if let Some(id) = id {
                f.insert("from_chat_id".into(), json!(id));
            }
        }
    }
    // `from_user` goes after the chat fields; rebuild in that order.
    if let Some(user) = f.remove("from_user") {
        f.insert("from_user".into(), user);
    }
    if let Some(post) = h.channel_post {
        f.insert("channel_post".into(), json!(post));
    }
    if let Some(author) = h.post_author.as_deref().filter(|a| !a.is_empty()) {
        f.insert("post_author".into(), json!(sanitize_name(author)));
    }
    if let Some(post) = h.channel_post {
        let domain = link_domain();
        if let Some(u) = f
            .get("from_username")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        {
            let link = format!("https://{domain}/{u}/{post}");
            f.insert("post_link".into(), json!(link));
        } else if let Some(id) = f.get("from_chat_id").and_then(Value::as_i64) {
            let short = i128::from(id).abs() % 10_000_000_000;
            f.insert(
                "post_link".into(),
                json!(format!("https://{domain}/c/{short}/{post}")),
            );
        }
    }
    Some(if f.is_empty() {
        Value::Bool(true)
    } else {
        Value::Object(f)
    })
}

// ---------------------------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------------------------

fn sender_core(msg: &Message) -> Option<tg_core::ids::Entity> {
    msg.sender.as_ref().map(core_entity)
}

/// `count` of every reaction result (`[]` for an unknown reactions object).
fn reaction_counts(reactions: Option<&enums::MessageReactions>) -> Option<Vec<Option<i64>>> {
    reactions.map(|r| match r {
        enums::MessageReactions::MessageReactions(r) => r
            .results
            .iter()
            .map(|c| match c {
                enums::ReactionCount::ReactionCount(c) => Some(i64::from(c.count)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

/// Views, forwards and reaction counts of the message.
pub(crate) fn engagement(msg: &Message) -> Option<Map<String, Value>> {
    let (views, forwards, reactions) = match &msg.raw {
        enums::Message::Message(m) => (m.views, m.forwards, m.reactions.as_ref()),
        enums::Message::Service(m) => (None, None, m.reactions.as_ref()),
        _ => (None, None, None),
    };
    let counts = reaction_counts(reactions);
    engagement_dict(&Engagement {
        views: views.map(i64::from),
        forwards: forwards.map(i64::from),
        reactions: counts.as_deref(),
    })
}

fn engagement_line(msg: &Message) -> String {
    let (views, forwards, reactions) = match &msg.raw {
        enums::Message::Message(m) => (m.views, m.forwards, m.reactions.as_ref()),
        enums::Message::Service(m) => (None, None, m.reactions.as_ref()),
        _ => (None, None, None),
    };
    let counts = reaction_counts(reactions);
    engagement_info(&Engagement {
        views: views.map(i64::from),
        forwards: forwards.map(i64::from),
        reactions: counts.as_deref(),
    })
}

/// The TL class name of a service action (`MessageActionPinMessage`).
pub(crate) fn action_class(a: &enums::MessageAction) -> String {
    let dbg = format!("{a:?}");
    let end = dbg
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(dbg.len());
    format!("MessageAction{}", dbg.get(..end).unwrap_or(""))
}

/// The body text and whether it came from rich blocks.
fn body(msg: &Message) -> (String, bool) {
    let text = message_text(msg).map_or_else(String::new, |t| {
        sanitize_user_content(Some(t), MESSAGE_BODY_MAX_LENGTH, false)
    });
    if text.is_empty()
        && let Some(m) = msg.as_message()
    {
        let rich_text = rich::rich_message_text(m);
        if !rich_text.is_empty() {
            return (
                sanitize_user_content(Some(&rich_text), MESSAGE_BODY_MAX_LENGTH, false),
                true,
            );
        }
    }
    (text, false)
}

fn poll(msg: &Message) -> Option<Value> {
    let Some(enums::MessageMedia::Poll(p)) = media(msg) else {
        return None;
    };
    let enums::Poll::Poll(poll) = &p.poll else {
        return None;
    };
    let enums::TextWithEntities::TextWithEntities(q) = &poll.question else {
        return None;
    };
    let answers: Vec<Value> = poll
        .answers
        .iter()
        .map(|a| {
            let text = match a {
                enums::PollAnswer::PollAnswer(a) => &a.text,
                enums::PollAnswer::InputPollAnswer(a) => &a.text,
                _ => return json!("[empty]"),
            };
            let enums::TextWithEntities::TextWithEntities(t) = text else {
                return json!("[empty]");
            };
            json!(sanitize_user_content(
                Some(&t.text),
                MESSAGE_BODY_MAX_LENGTH,
                false
            ))
        })
        .collect();
    Some(json!({
        "question": sanitize_user_content(Some(&q.text), MESSAGE_BODY_MAX_LENGTH, false),
        "answers": answers,
    }))
}

/// The JSON record of a message, without forward origins.
#[allow(dead_code)] // for the other read tools
pub(crate) fn message_to_dict(
    msg: &Message,
    chat_id: Option<i64>,
    forum: bool,
) -> Map<String, Value> {
    message_to_dict_with(msg, chat_id, forum, &FwdEntities::new())
}

/// The compact JSON record of a message.
#[allow(clippy::too_many_lines)]
pub(crate) fn message_to_dict_with(
    msg: &Message,
    chat_id: Option<i64>,
    forum: bool,
    fwd: &FwdEntities,
) -> Map<String, Value> {
    let sender = sender_core(msg);
    let mut d = Map::new();
    d.insert("id".into(), json!(msg.id()));
    d.insert(
        "sender".into(),
        json!(tg_core::format::sender_name(sender.as_ref())),
    );
    d.insert("date".into(), json!(isoformat_utc(i64::from(msg.date()))));
    if let Some(sid) = msg.sender_id() {
        d.insert("sender_id".into(), json!(sid));
    }
    if let Some(u) = tg_core::format::sender_username(sender.as_ref()) {
        d.insert("username".into(), json!(u));
    }
    if msg.out() {
        d.insert("out".into(), json!(true));
    }
    let (text, rich) = body(msg);
    if !text.is_empty() {
        d.insert("text".into(), json!(text));
    }
    if rich {
        d.insert("rich".into(), json!(true));
    }
    let emojis = custom_emoji_metadata(msg);
    if !emojis.is_empty() {
        d.insert("custom_emojis".into(), Value::Array(emojis));
    }
    let links = link_metadata(msg);
    if !links.is_empty() {
        d.insert("links".into(), Value::Array(links));
    }
    let formatting = message_formatting(msg);
    if !formatting.is_empty() {
        d.insert("formatting".into(), json!(formatting));
    }
    let label = media_label(msg);
    if !label.is_empty() {
        d.insert("media".into(), json!(label));
    }
    if let Some(m) = msg.as_message() {
        let rich_media = rich::rich_message_media(m);
        if !rich_media.is_empty() {
            let list: Vec<Value> = rich_media
                .iter()
                .map(|r| json!({"type": r.kind, "id": r.id.to_string()}))
                .collect();
            d.insert("rich_media".into(), Value::Array(list));
        }
    }
    if let Some(page) = web_preview(msg)
        && !page.url.is_empty()
    {
        let mut w = Map::new();
        w.insert("url".into(), json!(page.url));
        for (k, v) in [
            ("site_name", &page.site_name),
            ("title", &page.title),
            ("description", &page.description),
        ] {
            if let Some(v) = v.as_deref().filter(|v| !v.is_empty()) {
                w.insert(k.into(), json!(sanitize_user_content(Some(v), 4096, false)));
            }
        }
        d.insert("web_preview".into(), Value::Object(w));
    }
    if let Some(p) = poll(msg) {
        d.insert("poll".into(), p);
    }
    if !text.is_empty() && is_transcribable(msg) {
        if let Some(duration) = voice_duration(msg) {
            d.insert("duration".into(), json!(duration));
        }
    } else if text.is_empty()
        && let Some(info) = voice_attachment_info(msg, chat_id)
    {
        if let Some(duration) = info.duration {
            d.insert("duration".into(), json!(duration));
        }
        match info.status {
            TranscriptStatus::Ready { text, source } => {
                d.insert("transcript".into(), json!(text));
                d.insert("transcript_source".into(), json!(source));
                d.insert(
                    "transcript_note".into(),
                    json!("Machine transcript, not a verbatim quote."),
                );
            }
            TranscriptStatus::Pending => {
                d.insert("transcript_status".into(), json!("pending"));
            }
            TranscriptStatus::Unknown => {}
        }
    }
    if let Some(g) = msg
        .as_message()
        .and_then(|m| m.grouped_id)
        .filter(|&g| g != 0)
    {
        d.insert("grouped_id".into(), json!(g));
    }
    if let Some(t) = message_topic_id(msg, forum).filter(|&t| t != 0) {
        d.insert("topic".into(), json!(t));
    }
    if let Some(r) = message_reply_id(msg) {
        d.insert("reply_to".into(), json!(r));
    }
    if let Some(q) = reply_quote(msg) {
        d.insert("reply_quote".into(), Value::Object(q));
    }
    if let Some(f) = forwarded(msg, fwd) {
        d.insert("forwarded".into(), f);
    }
    if let Some(m) = msg.as_message() {
        if let Some(v) = m.via_bot_id.filter(|&v| v != 0) {
            d.insert("via_bot_id".into(), json!(v));
        }
        if let Some(e) = m.edit_date.filter(|&e| e != 0) {
            d.insert("edited".into(), json!(isoformat_utc(i64::from(e))));
        }
        if m.pinned {
            d.insert("pinned".into(), json!(true));
        }
    }
    if let Some(e) = engagement(msg) {
        d.insert("engagement".into(), Value::Object(e));
    }
    if let Some(enums::MessageReplies::MessageReplies(r)) =
        msg.as_message().and_then(|m| m.replies.as_ref())
    {
        d.insert("comments".into(), json!(r.replies));
    }
    let buttons = inline_button_texts(msg);
    if !buttons.is_empty() {
        d.insert("buttons".into(), json!(buttons));
    }
    let urls = link_urls(msg);
    if !urls.is_empty() {
        d.insert("link_urls".into(), json!(urls));
    }
    if let Some(a) = action(msg) {
        d.insert("action".into(), json!(action_class(a)));
    }
    let ttl = match &msg.raw {
        enums::Message::Message(m) => m.ttl_period,
        enums::Message::Service(m) => m.ttl_period,
        _ => None,
    };
    if let Some(ttl) = ttl.filter(|&t| t != 0) {
        d.insert("ttl_period".into(), json!(ttl));
    }
    d
}

/// The one-line text form of a message, without forward origins (the line only
/// says `forwarded`, so origins do not matter here).
pub(crate) fn format_message_line(msg: &Message, chat_id: Option<i64>, forum: bool) -> String {
    let sender = sender_core(msg);
    let mut parts = vec![
        format!("ID: {}", msg.id()),
        tg_core::format::sender_info(sender.as_ref(), msg.sender_id()),
        format!("Date: {}", date_str(msg.date())),
    ];
    if let Some(t) = message_topic_id(msg, forum).filter(|&t| t != 0) {
        parts.push(format!("topic {t}"));
    }
    if let Some(r) = message_reply_id(msg) {
        parts.push(format!("reply to {r}"));
    }
    if let Some(q) = reply_quote(msg) {
        let text = q.get("text").and_then(Value::as_str).unwrap_or("");
        let preview = text.replace(['\n', '\t'], " ");
        let preview = if preview.chars().count() > 60 {
            format!("{}…", preview.chars().take(60).collect::<String>())
        } else {
            preview
        };
        parts.push(format!("quoting \"{preview}\""));
    }
    let mut flags = Vec::new();
    let label = media_label(msg);
    if !label.is_empty() {
        flags.push(format!("📎 {label}"));
    }
    if let Some(m) = msg.as_message() {
        if let Some(g) = m.grouped_id.filter(|&g| g != 0) {
            flags.push(format!("album:{g}"));
        }
        if m.fwd_from.is_some() {
            flags.push("forwarded".into());
        }
        if m.edit_date.is_some_and(|e| e != 0) {
            flags.push("edited".into());
        }
        if m.via_bot_id.is_some_and(|v| v != 0) {
            flags.push("via_bot".into());
        }
        if m.pinned {
            flags.push("pinned".into());
        }
    }
    let buttons = inline_button_texts(msg);
    if !buttons.is_empty() {
        flags.push(format!("buttons:{}", buttons.len()));
    }
    if let Some(a) = action(msg) {
        flags.push(format!("service:{}", action_class(a)));
    }
    if !flags.is_empty() {
        parts.push(flags.join(", "));
    }
    let eng = engagement_line(msg);
    let eng = tg_core::strconv::strip(eng.trim_start_matches([' ', '|']));
    if !eng.is_empty() {
        parts.push(eng.to_owned());
    }
    let emojis = custom_emoji_metadata(msg);
    if !emojis.is_empty() {
        parts.push(format!("custom_emojis: {}", dumps(&Value::Array(emojis))));
    }
    let links = links_line_part(msg);
    if !links.is_empty() {
        parts.push(links);
    }
    let (raw, rich) = body(msg);
    if rich {
        parts.push("rich".into());
    }
    let text = if raw.is_empty() {
        voice_attachment_info(msg, chat_id)
            .map_or_else(|| "[empty]".to_owned(), |i| render_voice_text(&i))
    } else {
        if is_transcribable(msg)
            && let Some(d) = voice_duration(msg)
        {
            parts.push(format!("voice {}", format_duration(Some(d))));
        }
        raw
    };
    let safe = text.replace('\n', "\\n").replace('\t', "\\t");
    format!("{} | Message: {safe}", parts.join(" | "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(snake("TextUrl"), "text_url");
        assert_eq!(
            snake("InputMessageEntityMentionName"),
            "input_message_entity_mention_name"
        );
        assert_eq!(format_duration(None), "?:??");
        assert_eq!(format_duration(Some(23)), "0:23");
        assert_eq!(format_duration(Some(3723)), "1:02:03");
        assert_eq!(date_str(0), "1970-01-01 00:00:00+00:00");
        assert_eq!(
            action_class(&enums::MessageAction::PinMessage),
            "MessageActionPinMessage"
        );
    }
}
