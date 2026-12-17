//! Sending and editing text: `send_message`, `send_scheduled_message`, `edit_message`, and the
//! send-as tools `get_send_as` / `set_default_send_as`, with the parse-mode, rich-message,
//! date-chip and custom-emoji handling they share.

use std::sync::Arc;

use serde_json::{Value, json};
use tg_client::entity::input_user_of;
use tg_client::messages::{entity_map, marked_peer_id};
use tg_client::text::{
    MentionTarget, ParseMode, TextEntity, parse_message_text, sanitize_parse_mode,
};
use tg_client::{Entity, PeerRef, ResolveError, SendOptions};
use tg_core::errors::{is_premium_rpc_error, privacy_refusal};
use tg_core::format::{RichSource, is_rich_parse_mode, rich_source};
use tg_core::policy::PolicyAction;
use tg_core::sanitize::{format_tool_result, sanitize_name};
use tg_core::strconv;
use tg_core::time::{DateTime, ScheduleDate, parse_schedule_date};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::common::{chat_arg, opt_peer_arg, raw_arg};
use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, validate_target,
    with_account,
};
use crate::runtime::Account;

/// Registers the tools of this file.
pub(super) fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("send_message", send_message)?;
    reg.register("send_scheduled_message", send_scheduled_message)?;
    reg.register("edit_message", edit_message)?;
    reg.register("get_send_as", get_send_as)?;
    reg.register("set_default_send_as", set_default_send_as)?;
    Ok(())
}

const SEND_AS_SELF_LABEL: &str = "your own account";

/// The error the client gives when the answer to a send does not contain the new message.
const SENT_NOT_FOUND: &str = "The sent message was not found in the answer";

const CUSTOM_EMOJI_SHAPE: &str = r#"{"emoji": "<fallback emoji>", "id": "<document id>"}"#;

/// The generic error reply with the tool's code, for a failure that is not a Telegram error
/// (a bad value, a number out of range, ...).
pub(crate) fn generic_error(tool: &str) -> String {
    error_reply(tool, &ResolveError::NotFound(String::new()))
}

/// A random `random_id` in `0..2^62`.
pub(crate) fn random_id() -> i64 {
    tg_client::random_id() & (i64::MAX >> 1)
}

/// The current time as an aware UTC datetime.
fn now_utc() -> DateTime {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    DateTime::utc(
        i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        d.subsec_micros(),
    )
}

/// The input peer of a resolved entity.
fn input_of(entity: &Entity) -> Result<enums::InputPeer, ResolveError> {
    entity
        .input_peer()
        .ok_or_else(|| ResolveError::NotFound("Cannot get input peer".into()))
}

/// The client reference of a resolved entity.
fn peer_ref_of(entity: &Entity) -> PeerRef<'static> {
    match entity.peer() {
        Some((kind, id)) => PeerRef::Peer(kind, id),
        None => PeerRef::Id(0),
    }
}

/// The first and last name of a user joined, `""` for anything else.
pub(crate) fn peer_person_name(entity: Option<&Entity>) -> String {
    match entity {
        Some(Entity::User(u)) => [u.first_name.as_deref(), u.last_name.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Whether the logged-in account has Telegram Premium.
///
/// # Errors
/// The `get_me` request failure.
pub(crate) async fn account_is_premium(acc: &Account) -> Result<bool, ResolveError> {
    Ok(acc.client.get_me().await?.is_some_and(|me| me.premium))
}

/// The rich-message input for `text` in the given parse mode.
pub(crate) fn rich_input(parse_mode: &str, text: &str) -> enums::InputRichMessage {
    match rich_source(parse_mode) {
        RichSource::Html => enums::InputRichMessage::HTML(Box::new(types::InputRichMessageHTML {
            rtl: false,
            noautolink: false,
            html: text.to_owned(),
            files: None,
        })),
        RichSource::Markdown => {
            enums::InputRichMessage::Markdown(Box::new(types::InputRichMessageMarkdown {
                rtl: false,
                noautolink: false,
                markdown: text.to_owned(),
                files: None,
            }))
        }
    }
}

/// `types.InputReplyToMessage(reply_to_msg_id=id)`.
pub(crate) fn reply_to_message(id: i32) -> enums::InputReplyTo {
    enums::InputReplyTo::Message(Box::new(types::InputReplyToMessage {
        reply_to_msg_id: id,
        top_msg_id: None,
        reply_to_peer_id: None,
        quote_text: None,
        quote_entities: None,
        quote_offset: None,
        monoforum_peer_id: None,
        todo_item_id: None,
        poll_option: None,
        quote_rich: None,
    }))
}

/// An integer argument sent as a TL `int`; `Err` is the generic error when it does not fit.
fn tl_int(value: i64, tool: &str) -> Result<i32, String> {
    i32::try_from(value).map_err(|_| generic_error(tool))
}

/// A `messages.sendMessage` request with default flags (`random_id` filled in).
pub(crate) fn send_request(peer: enums::InputPeer, text: &str) -> functions::messages::SendMessage {
    functions::messages::SendMessage {
        no_webpage: false,
        silent: false,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        peer,
        reply_to: None,
        message: text.to_owned(),
        random_id: random_id(),
        reply_markup: None,
        entities: None,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
        rich_message: None,
    }
}

/// A `messages.editMessage` request that only sets the text.
fn edit_request(peer: enums::InputPeer, id: i32, text: &str) -> functions::messages::EditMessage {
    functions::messages::EditMessage {
        no_webpage: false,
        invert_media: false,
        peer,
        id,
        message: Some(text.to_owned()),
        media: None,
        reply_markup: None,
        entities: None,
        schedule_date: None,
        schedule_repeat_period: None,
        quick_reply_shortcut_id: None,
        rich_message: None,
    }
}

/// Parses `message` with `mode` (`None` = verbatim) and resolves mention links, dropping the
/// ones whose user cannot be found.
///
/// # Errors
/// Parse failures (as `NotFound`, which formats as the generic error) and request failures.
pub(crate) async fn parse_text(
    acc: &Account,
    message: &str,
    mode: Option<ParseMode>,
) -> Result<(String, Vec<enums::MessageEntity>), ResolveError> {
    let parsed =
        parse_message_text(message, mode).map_err(|e| ResolveError::NotFound(e.to_string()))?;
    let mut entities = Vec::with_capacity(parsed.entities.len());
    for e in parsed.entities {
        match e {
            TextEntity::Entity(e) => entities.push(e),
            TextEntity::Mention(m) => {
                let peer = match &m.target {
                    MentionTarget::UserId(id) => PeerRef::Id(*id),
                    MentionTarget::Reference(r) => PeerRef::Text(r),
                };
                match acc.client.get_input_entity(peer).await {
                    Ok(p) => {
                        if let Some(user) = input_user_of(&p) {
                            entities.push(m.into_entity(user));
                        }
                    }
                    Err(ResolveError::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok((parsed.text, entities))
}

/// The parse mode of an explicit `parse_mode` argument (`None` and `""` mean plain text).
///
/// # Errors
/// An unknown mode.
pub(crate) fn explicit_parse_mode(mode: Option<&str>) -> Result<Option<ParseMode>, ResolveError> {
    sanitize_parse_mode(mode).map_err(|e| ResolveError::NotFound(e.to_string()))
}

/// The id of a message inside an update, if the update carries one.
fn update_message_id(u: &enums::Update) -> Option<i32> {
    let m = match u {
        enums::Update::NewMessage(u) => &u.message,
        enums::Update::NewChannelMessage(u) => &u.message,
        enums::Update::EditMessage(u) => &u.message,
        enums::Update::EditChannelMessage(u) => &u.message,
        enums::Update::NewScheduledMessage(u) => &u.message,
        enums::Update::QuickReplyMessage(u) => &u.message,
        enums::Update::BotNewBusinessMessage(u) => &u.message,
        enums::Update::BotEditBusinessMessage(u) => &u.message,
        _ => return None,
    };
    match m {
        enums::Message::Message(m) => Some(m.id),
        enums::Message::Service(m) => Some(m.id),
        enums::Message::Empty(m) => Some(m.id),
        _ => None,
    }
}

/// The id of the message a raw send created, when the answer names it.
pub(crate) fn first_sent_message_id(result: &enums::Updates) -> Option<i32> {
    let updates = match result {
        enums::Updates::UpdateShortSentMessage(s) => return Some(s.id),
        enums::Updates::UpdateShortMessage(s) => return Some(s.id),
        enums::Updates::UpdateShortChatMessage(s) => return Some(s.id),
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        _ => return None,
    };
    for u in updates {
        if let enums::Update::MessageID(m) = u {
            return Some(m.id);
        }
        if let Some(id) = update_message_id(u) {
            return Some(id);
        }
    }
    None
}

/// `append_first_sent_message_id`: `"<text>\nMessageIDs: [id]"` (`[null]` when unknown).
#[allow(dead_code)] // For tools that send one message with a raw request (create_poll, send_contact).
pub(crate) fn append_first_sent_message_id(result_text: &str, result: &enums::Updates) -> String {
    let id = first_sent_message_id(result).map_or_else(|| "null".to_owned(), |id| id.to_string());
    format!("{result_text}\nMessageIDs: [{id}]")
}

/// The success reply of a send, with the new message id when known.
pub(crate) fn sent_result(id: Option<i32>) -> String {
    match id {
        Some(id) => format!("Message sent successfully. message_id={id}"),
        None => "Message sent successfully.".to_owned(),
    }
}

/// Sends `text` as a server-parsed rich message; the JSON result.
///
/// # Errors
/// Request failures other than a Premium refusal.
pub(crate) async fn send_rich(
    acc: &Account,
    peer: enums::InputPeer,
    text: &str,
    parse_mode: &str,
    reply_to: Option<i64>,
    silent: bool,
    tool: &str,
) -> Result<String, ResolveError> {
    let extras = SendExtras::default();
    send_rich_with(acc, peer, text, parse_mode, reply_to, silent, &extras, tool).await
}

/// The reply when rich formatting needs Premium: nothing was sent, so it is an error.
fn premium_refusal(tool: &str) -> String {
    let text = tg_core::format::premium_required_result(tool);
    crate::app::record_error(&text);
    text
}

/// Options of a send beyond text, reply and sound: link preview, protection, schedule and
/// identity.
#[derive(Debug, Clone, Default)]
pub(crate) struct SendExtras {
    /// Do not show a link preview.
    pub(crate) no_webpage: bool,
    /// Forbid forwarding and saving the message.
    pub(crate) noforwards: bool,
    /// Put the message in the scheduled queue for this moment.
    pub(crate) schedule: Option<DateTime>,
    /// Post as this identity.
    pub(crate) send_as: Option<enums::InputPeer>,
}

impl SendExtras {
    /// The `schedule_date` of the request.
    pub(crate) fn schedule_date(&self) -> Option<i32> {
        self.schedule
            .as_ref()
            .map(|d| i32::try_from(d.msg_timestamp()).unwrap_or(i32::MAX))
    }

    /// Sets the options on a `messages.sendMessage` request.
    pub(crate) fn apply(&self, req: &mut functions::messages::SendMessage) {
        req.no_webpage = self.no_webpage;
        req.noforwards = self.noforwards;
        req.schedule_date = self.schedule_date();
        req.send_as.clone_from(&self.send_as);
    }

    /// The success reply of a plain send: [`sent_result`], or the scheduled time and id.
    fn reply(&self, id: Option<i32>) -> String {
        match &self.schedule {
            None => sent_result(id),
            Some(dt) => {
                let id = id.map_or_else(|| "null".to_owned(), |id| id.to_string());
                format!("Message scheduled for {}. message_id={id}", dt.isoformat())
            }
        }
    }
}

/// [`send_rich`] with [`SendExtras`].
///
/// # Errors
/// Request failures other than a Premium refusal.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_rich_with(
    acc: &Account,
    peer: enums::InputPeer,
    text: &str,
    parse_mode: &str,
    reply_to: Option<i64>,
    silent: bool,
    extras: &SendExtras,
    tool: &str,
) -> Result<String, ResolveError> {
    if !account_is_premium(acc).await? {
        return Ok(premium_refusal("send_message"));
    }
    let mut req = send_request(peer, text);
    if let Some(r) = reply_to.filter(|r| *r != 0) {
        match i32::try_from(r) {
            Ok(r) => req.reply_to = Some(reply_to_message(r)),
            Err(_) => return Ok(generic_error(tool)),
        }
    }
    req.rich_message = Some(rich_input(parse_mode, text));
    req.silent = silent;
    extras.apply(&mut req);
    match acc.client.invoke(&req).await {
        Ok(result) => {
            acc.client.feed_own_updates(&result);
            let mut answer = json!({
                "sent": true,
                "rich": true,
                "message_id": first_sent_message_id(&result),
            });
            if let (Some(dt), Some(obj)) = (&extras.schedule, answer.as_object_mut()) {
                obj.insert("scheduled_for".into(), json!(dt.isoformat()));
            }
            Ok(tg_core::json::dumps_value(&answer))
        }
        Err(e) if e.rpc().is_some_and(|r| is_premium_rpc_error(&r.message)) => {
            Ok(premium_refusal("send_message"))
        }
        Err(e) => Err(e.into()),
    }
}

/// Edits a message with server-parsed rich content; the JSON result.
async fn edit_rich(
    acc: &Account,
    peer: enums::InputPeer,
    message_id: i64,
    text: &str,
    parse_mode: &str,
    no_webpage: bool,
) -> Result<String, ResolveError> {
    const TOOL: &str = "edit_message";
    if !account_is_premium(acc).await? {
        return Ok(premium_refusal(TOOL));
    }
    let id = match tl_int(message_id, TOOL) {
        Ok(id) => id,
        Err(reply) => return Ok(reply),
    };
    let mut req = edit_request(peer, id, text);
    req.rich_message = Some(rich_input(parse_mode, text));
    req.no_webpage = no_webpage;
    match acc.client.invoke(&req).await {
        Ok(result) => {
            acc.client.feed_own_updates(&result);
            Ok(tg_core::json::dumps_value(&json!({
                "sent": true,
                "rich": true,
                "edited_message_id": message_id,
            })))
        }
        Err(e) if e.rpc().is_some_and(|r| r.message == "MESSAGE_NOT_MODIFIED") => {
            Ok(tg_core::json::dumps_value(&json!({
                "sent": false,
                "rich": true,
                "edited_message_id": message_id,
                "not_modified": true,
            })))
        }
        Err(e) if e.rpc().is_some_and(|r| is_premium_rpc_error(&r.message)) => {
            Ok(premium_refusal(TOOL))
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------------------
// Date chips and custom emoji entities
// ---------------------------------------------------------------------------------------

/// Why plain-text entities could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlainError {
    /// The message returned to the caller.
    Reply(String),
    /// An unexpected failure (the generic error reply).
    Generic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SpanKind {
    Emoji(i64),
    Date {
        unix: i64,
        short_date: bool,
        long_date: bool,
        short_time: bool,
    },
}

/// One entity with UTF-16 offsets and the label used in overlap errors.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    offset: i64,
    length: i64,
    label: String,
    kind: SpanKind,
}

/// The error for `format_date` combined with a parse mode.
pub(crate) fn chip_conflict(parse_mode: Option<&str>) -> Option<&'static str> {
    parse_mode
        .filter(|p| !p.is_empty())
        .map(|_| "format_date needs plain-text messages (leave parse_mode unset).")
}

/// The error for `custom_emojis` or `format_date` combined with a parse mode (`custom_emojis`
/// is whether the list is non-empty).
pub(crate) fn plain_text_conflict(
    parse_mode: Option<&str>,
    format_date: Option<&str>,
    custom_emojis: bool,
) -> Option<&'static str> {
    let pm = parse_mode.is_some_and(|p| !p.is_empty());
    if pm && custom_emojis {
        return Some("custom_emojis needs plain-text messages (leave parse_mode unset).");
    }
    if pm && format_date.is_some_and(|f| !f.is_empty()) {
        return chip_conflict(parse_mode);
    }
    None
}

fn utf16_len(chars: &[char]) -> i64 {
    chars
        .iter()
        .map(|c| i64::try_from(c.len_utf16()).unwrap_or(2))
        .sum()
}

/// The first index at or after `start` where `needle` occurs, over code points.
fn find_chars(hay: &[char], needle: &[char], start: usize) -> Option<usize> {
    if needle.is_empty() {
        return (start <= hay.len()).then_some(start);
    }
    if needle.len() > hay.len() {
        return None;
    }
    (start..=hay.len() - needle.len()).find(|&i| hay.get(i..i + needle.len()) == Some(needle))
}

const fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 31,
    }
}

/// Days since the Unix epoch of a proleptic Gregorian date.
const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The current year in the server's local time zone.
fn current_year() -> i64 {
    i64::from(jiff::ZonedDateTime::now().year())
}

/// The date-chip entity for `format_date`. The date is read in the server's local time zone.
fn date_span(message: &[char], format_date: &str, now_year: i64) -> Result<Span, PlainError> {
    let fd: Vec<char> = format_date.chars().collect();
    let Some(idx) = find_chars(message, &fd, 0) else {
        return Err(PlainError::Reply(format!(
            "format_date '{format_date}' was not found in the message text."
        )));
    };
    let bad = || {
        PlainError::Reply(format!(
            "format_date '{format_date}' must look like 13/09, 13/09/2026 or 13/09 17:00."
        ))
    };
    let tokens: Vec<&str> = strconv::split_whitespace(format_date).collect();
    let Some(first) = tokens.first() else {
        return Err(PlainError::Generic);
    };
    let parts: Vec<&str> = first.split('/').collect();
    if !matches!(parts.len(), 2 | 3) || parts.iter().any(|p| !strconv::is_digit_str(p)) {
        return Err(bad());
    }
    let mut clock: Option<Vec<&str>> = None;
    if tokens.len() == 2 {
        let c: Vec<&str> = tokens
            .get(1)
            .map_or_else(Vec::new, |t| t.split(':').collect());
        if c.len() != 2 || c.iter().any(|p| !strconv::is_digit_str(p)) {
            return Err(bad());
        }
        clock = Some(c);
    }
    if tokens.len() > 2 {
        return Err(bad());
    }
    let invalid = || PlainError::Reply(format!("format_date '{format_date}' is not a valid date."));
    // Parse every component first (a non-decimal digit such as '²' is invalid).
    let int = |s: &str| strconv::parse_int(s).ok_or_else(invalid);
    let day = int(parts.first().copied().unwrap_or(""))?;
    let month = int(parts.get(1).copied().unwrap_or(""))?;
    let year = match parts.get(2) {
        Some(y) => Some(int(y)?),
        None => None,
    };
    let (hour, minute) = match &clock {
        Some(c) => (
            Some(int(c.first().copied().unwrap_or(""))?),
            Some(int(c.get(1).copied().unwrap_or(""))?),
        ),
        None => (None, None),
    };
    // Components must fit in a 32-bit int; anything larger is the generic error.
    let c_int = |v: &strconv::WideInt| -> Result<i64, PlainError> {
        v.as_i64()
            .filter(|v| i32::try_from(*v).is_ok())
            .ok_or(PlainError::Generic)
    };
    let day = c_int(&day)?;
    let month = c_int(&month)?;
    let year = match &year {
        Some(y) => c_int(y)?,
        None => now_year,
    };
    let hour = hour.as_ref().map(c_int).transpose()?.unwrap_or(0);
    let minute = minute.as_ref().map(c_int).transpose()?.unwrap_or(0);
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
    {
        return Err(invalid());
    }
    let unix = local_timestamp(year, month, day, hour, minute)
        .unwrap_or_else(|| days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60);
    Ok(Span {
        offset: utf16_len(message.get(..idx).unwrap_or(&[])),
        length: utf16_len(&fd),
        label: format!("format_date '{format_date}'"),
        kind: SpanKind::Date {
            unix,
            short_date: parts.len() == 2,
            long_date: parts.len() == 3,
            short_time: clock.is_some(),
        },
    })
}

/// Seconds since the epoch of a wall-clock time in the server's local time zone (a time that
/// falls in a DST gap is moved forward, like `mktime`).
fn local_timestamp(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> Option<i64> {
    let dt = jiff::civil::DateTime::new(
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
        i8::try_from(hour).ok()?,
        i8::try_from(minute).ok()?,
        0,
        0,
    )
    .ok()?;
    let zoned = dt.to_zoned_datetime(jiff::tz::TimeZone::system()).ok()?;
    Some(zoned.timestamp().as_second())
}

const fn is_skin_tone(c: char) -> bool {
    matches!(c as u32, 0x1F3FB..=0x1F3FF)
}

/// Whether the character continues the emoji before it (ZWJ, variation selector, keycap, skin
/// tone or tag).
fn extends_emoji(c: char) -> bool {
    matches!(c, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}' | '\u{20e3}')
        || is_skin_tone(c)
        || matches!(c as u32, 0xE0020..=0xE007F)
}

const fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

/// Whether `text[i]` starts a keycap sequence (`#`, `*` or a digit before VS16 or U+20E3).
fn is_keycap_base(text: &[char], i: usize) -> bool {
    text.get(i).is_some_and(|c| "#*0123456789".contains(*c))
        && text
            .get(i + 1)
            .is_some_and(|c| matches!(c, '\u{fe0f}' | '\u{20e3}'))
}

/// Whether the character falls in one of the emoji ranges.
fn is_emoji_char(c: char) -> bool {
    "\u{200d}\u{fe0f}\u{2139}\u{2934}\u{2935}\u{3030}\u{303d}\u{3297}\u{3299}".contains(c)
        || matches!(
            c as u32,
            0x2190..=0x21FF
                | 0x2300..=0x23FF
                | 0x2460..=0x24FF
                | 0x25A0..=0x27BF
                | 0x2B00..=0x2BFF
                | 0x1F000..=0x1FAFF
        )
}

/// Whether the character is a letter or digit.
fn is_alnum(c: char) -> bool {
    c != '_' && tg_core::unicode::is_word(c)
}

/// Whether the text looks like a single emoji: emoji characters only, no spaces or letters,
/// no dangling joiner and whole flag pairs.
fn looks_like_emoji(text: &[char]) -> bool {
    let (Some(&first), Some(&last)) = (text.first(), text.last()) else {
        return false;
    };
    if first == '\u{200d}' || first == '\u{fe0f}' || is_skin_tone(first) {
        return false;
    }
    if last == '\u{200d}' || text.iter().filter(|c| is_regional_indicator(**c)).count() % 2 == 1 {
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
        strconv::is_space(c) || (is_alnum(c) && c != 'ℹ' && !is_keycap_base(text, i))
    })
}

/// Whether `text[start..end]` is only part of a longer emoji (joined, modified or half of a
/// flag pair).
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
    let run = text
        .get(..start)
        .unwrap_or(&[])
        .iter()
        .rev()
        .take_while(|c| is_regional_indicator(**c))
        .count();
    run % 2 == 1
}

/// The starts of the occurrences of `fallback` that are not part of a longer emoji.
fn standalone_occurrences(text: &[char], fallback: &[char]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut found = find_chars(text, fallback, 0);
    while let Some(start) = found {
        let end = start + fallback.len();
        if inside_longer_emoji(text, start, end) {
            found = find_chars(text, fallback, start + 1);
        } else {
            out.push(start);
            found = find_chars(text, fallback, end);
        }
    }
    out
}

/// A positive custom emoji id from a JSON number or a string of digits.
fn custom_emoji_id(value: &Value) -> Option<i64> {
    match value {
        Value::String(s) => {
            if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let digits = s.trim_start_matches('0');
            if digits.len() > 19 {
                return None;
            }
            let v: u64 = if digits.is_empty() {
                0
            } else {
                digits.parse().ok()?
            };
            i64::try_from(v).ok().filter(|v| *v > 0)
        }
        Value::Number(n) => n.as_i64().filter(|v| *v > 0),
        _ => None,
    }
}

/// Validates one `custom_emojis` entry: its fallback emoji and id.
fn custom_emoji_item(item: &Value) -> Result<(&str, i64), String> {
    let Some(obj) = item
        .as_object()
        .filter(|o| o.len() == 2 && o.contains_key("emoji") && o.contains_key("id"))
    else {
        return Err(format!(
            "Each custom_emojis entry must be {CUSTOM_EMOJI_SHAPE}."
        ));
    };
    let fallback = obj.get("emoji").unwrap_or(&Value::Null);
    let Some(text) = fallback
        .as_str()
        .filter(|s| looks_like_emoji(&s.chars().collect::<Vec<_>>()))
    else {
        return Err(format!(
            "custom_emojis emoji {} must be the fallback emoji alone, without text or spaces.",
            tg_mcp::reprfmt::repr(fallback)
        ));
    };
    let raw_id = obj.get("id").unwrap_or(&Value::Null);
    let Some(id) = custom_emoji_id(raw_id) else {
        return Err(format!(
            "custom_emojis id {} must be a positive 64-bit integer (an int or a string of \
             digits).",
            tg_mcp::reprfmt::repr(raw_id)
        ));
    };
    Ok((text, id))
}

/// Custom emoji spans for every standalone occurrence of each entry's fallback emoji.
fn custom_emoji_spans(text: &[char], items: &[Value]) -> Result<Vec<Span>, String> {
    let mut spans = Vec::new();
    for item in items {
        let (fallback, id) = custom_emoji_item(item)?;
        let fb: Vec<char> = fallback.chars().collect();
        let starts = standalone_occurrences(text, &fb);
        if starts.is_empty() {
            return Err(format!(
                "custom_emojis emoji '{fallback}' was not found as a standalone emoji in the \
                 message text (it may appear only inside a longer emoji such as 👍🏽)."
            ));
        }
        let label = format!("custom emoji '{fallback}' ({id})");
        for start in starts {
            spans.push(Span {
                offset: utf16_len(text.get(..start).unwrap_or(&[])),
                length: utf16_len(&fb),
                label: label.clone(),
                kind: SpanKind::Emoji(id),
            });
        }
    }
    Ok(spans)
}

/// The date-chip and custom-emoji entities of a plain-text message, sorted by offset.
/// `format_date` and `custom_emojis` are only used when non-empty.
///
/// # Errors
/// The error text for the caller, or [`PlainError::Generic`] for an unexpected failure.
pub(crate) fn plain_entities(
    text: &str,
    format_date: Option<&str>,
    custom_emojis: Option<&[Value]>,
) -> Result<Vec<enums::MessageEntity>, PlainError> {
    plain_entities_at(text, format_date, custom_emojis, current_year)
}

fn plain_entities_at(
    text: &str,
    format_date: Option<&str>,
    custom_emojis: Option<&[Value]>,
    now_year: impl Fn() -> i64,
) -> Result<Vec<enums::MessageEntity>, PlainError> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    if let Some(items) = custom_emojis.filter(|v| !v.is_empty()) {
        spans.extend(custom_emoji_spans(&chars, items).map_err(PlainError::Reply)?);
    }
    if let Some(fd) = format_date.filter(|f| !f.is_empty()) {
        spans.push(date_span(&chars, fd, now_year())?);
    }
    spans.sort_by_key(|s| s.offset);
    for pair in spans.windows(2) {
        if let [before, after] = pair
            && after.offset < before.offset + before.length
        {
            return Err(PlainError::Reply(format!(
                "{} and {} overlap in the message text.",
                before.label, after.label
            )));
        }
    }
    let int = |v: i64| i32::try_from(v).map_err(|_| PlainError::Generic);
    spans
        .into_iter()
        .map(|s| {
            let (offset, length) = (int(s.offset)?, int(s.length)?);
            Ok(match s.kind {
                SpanKind::Emoji(document_id) => {
                    enums::MessageEntity::CustomEmoji(Box::new(types::MessageEntityCustomEmoji {
                        offset,
                        length,
                        document_id,
                    }))
                }
                SpanKind::Date {
                    unix,
                    short_date,
                    long_date,
                    short_time,
                } => enums::MessageEntity::FormattedDate(Box::new(
                    types::MessageEntityFormattedDate {
                        relative: false,
                        short_time,
                        long_time: false,
                        short_date,
                        long_date,
                        day_of_week: false,
                        offset,
                        length,
                        date: int(unix)?,
                    },
                )),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------------------

/// The non-empty `custom_emojis` list.
fn custom_emojis_arg(args: &Args) -> Option<&[Value]> {
    args.raw("custom_emojis")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .filter(|v| !v.is_empty())
}

/// An optional integer argument (values beyond `i64` cannot come through the schema-validated
/// JSON).
fn opt_int(args: &Args, name: &str) -> Result<Option<i64>, ToolError> {
    args.get::<Option<i64>>(name)
}

async fn send_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        send_message_on(app, acc, &args)
    })
    .await
}

async fn send_message_on(app: &App, acc: Arc<Account>, args: &Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_message";
    let target = match chat_arg(
        app,
        &acc,
        TOOL,
        "chat_id",
        &raw_arg(args, "chat_id"),
        PolicyAction::Write,
    )
    .await
    {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let reply = send_message_body(app, &acc, args, &target).await?;
    Ok(reply)
}

async fn send_message_body(
    app: &App,
    acc: &Account,
    args: &Args,
    target: &Target,
) -> Result<String, ToolError> {
    const TOOL: &str = "send_message";
    let message: String = args.get("message")?;
    let parse_mode: Option<String> = args.get("parse_mode")?;
    let format_date: Option<String> = args.get("format_date")?;
    let custom_emojis = custom_emojis_arg(args);
    let reply_to = opt_int(args, "reply_to")?;
    let silent: bool = args.get("silent")?;
    let mut extras = SendExtras {
        no_webpage: args.get("no_link_preview")?,
        noforwards: args.get("protect_content")?,
        ..SendExtras::default()
    };
    match opt_schedule(&raw_arg(args, "schedule_date")) {
        Ok(s) => extras.schedule = s,
        Err(reply) => return Ok(reply),
    }
    let send_as = match opt_peer_arg(
        app,
        acc,
        TOOL,
        "send_as",
        &raw_arg(args, "send_as"),
        PolicyAction::Write,
    )
    .await
    {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    if let Some(sender) = &send_as {
        match input_of(sender) {
            Ok(p) => extras.send_as = Some(p),
            Err(e) => return Ok(error_reply(TOOL, &e)),
        }
    }

    let entity = match resolve_entity(acc, target).await {
        Ok(e) => e,
        Err(e) => return Ok(error_reply(TOOL, &e)),
    };
    if app.policy.allowlist_enabled() {
        let ce = core_entity(&entity);
        if !app
            .policy
            .is_allowed(Some(target.ident()), Some(&ce), PolicyAction::Write)
        {
            let err = app
                .policy
                .check_access(Some(target.ident()), Some(&ce), PolicyAction::Write);
            return Ok(privacy_refusal(TOOL, err.as_deref()));
        }
    }
    if let Some(conflict) = plain_text_conflict(
        parse_mode.as_deref(),
        format_date.as_deref(),
        custom_emojis.is_some(),
    ) {
        return Ok(format!("Error: {conflict}"));
    }
    let result = send_message_inner(
        acc,
        &entity,
        &message,
        parse_mode.as_deref(),
        format_date.as_deref(),
        custom_emojis,
        reply_to,
        silent,
        &extras,
    )
    .await;
    Ok(result.unwrap_or_else(|e| error_reply(TOOL, &e)))
}

#[allow(clippy::too_many_arguments)]
async fn send_message_inner(
    acc: &Account,
    entity: &Entity,
    message: &str,
    parse_mode: Option<&str>,
    format_date: Option<&str>,
    custom_emojis: Option<&[Value]>,
    reply_to: Option<i64>,
    silent: bool,
    extras: &SendExtras,
) -> Result<String, ResolveError> {
    const TOOL: &str = "send_message";
    if let Some(mode) = parse_mode
        .map(strconv::lower)
        .filter(|m| is_rich_parse_mode(m))
    {
        return send_rich_with(
            acc,
            input_of(entity)?,
            message,
            &mode,
            reply_to,
            silent,
            extras,
            TOOL,
        )
        .await;
    }
    if format_date.is_some_and(|f| !f.is_empty()) || custom_emojis.is_some() {
        let entities = match plain_entities(message, format_date, custom_emojis) {
            Ok(e) => e,
            Err(PlainError::Reply(r)) => return Ok(format!("Error: {r}")),
            Err(PlainError::Generic) => return Ok(generic_error(TOOL)),
        };
        let mut req = send_request(input_of(entity)?, message);
        if let Some(r) = reply_to.filter(|r| *r != 0) {
            match tl_int(r, TOOL) {
                Ok(r) => req.reply_to = Some(reply_to_message(r)),
                Err(reply) => return Ok(reply),
            }
        }
        req.entities = Some(entities);
        req.silent = silent;
        extras.apply(&mut req);
        let result = acc.client.invoke(&req).await?;
        acc.client.feed_own_updates(&result);
        return Ok(extras.reply(first_sent_message_id(&result)));
    }
    let mode = explicit_parse_mode(parse_mode)?;
    let reply_to = match reply_to.map(|r| tl_int(r, TOOL)).transpose() {
        Ok(r) => r,
        Err(reply) => return Ok(reply),
    };
    let (text, entities) = parse_text(acc, message, mode).await?;
    let opts = SendOptions {
        entities,
        reply_to,
        silent,
        schedule: extras.schedule_date(),
        link_preview: !extras.no_webpage,
        noforwards: extras.noforwards,
        send_as: extras.send_as.clone(),
    };
    match acc
        .client
        .send_message(peer_ref_of(entity), &text, opts)
        .await
    {
        Ok(m) => Ok(extras.reply(Some(m.id()))),
        Err(ResolveError::NotFound(m)) if m == SENT_NOT_FOUND => Ok(extras.reply(None)),
        Err(e) => Err(e),
    }
}

async fn send_scheduled_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        send_scheduled_on(app, acc, &args)
    })
    .await
}

/// The `schedule_date` argument as `parse_schedule_date` sees it.
fn schedule_arg(value: &Value) -> (Option<i128>, String) {
    match value {
        Value::Number(n) => match n.as_i64() {
            Some(i) => (Some(i128::from(i)), String::new()),
            None => match n.as_u64() {
                Some(u) => (Some(i128::from(u)), String::new()),
                None => (None, n.to_string()),
            },
        },
        Value::Bool(b) => (Some(i128::from(*b)), String::new()),
        Value::String(s) => (None, s.clone()),
        other => (None, other.to_string()),
    }
}

/// An optional `schedule_date` argument as a date; `Err` is the reply for a date that does
/// not parse or is not in the future.
///
/// # Errors
/// The reply text.
pub(crate) fn opt_schedule(value: &Value) -> Result<Option<DateTime>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let (ts, text) = schedule_arg(value);
    let schedule = match ts {
        Some(ts) => ScheduleDate::Timestamp(ts),
        None => ScheduleDate::Text(&text),
    };
    parse_schedule_date(&schedule, now_utc()).map(Some)
}

async fn send_scheduled_on(app: &App, acc: Arc<Account>, args: &Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_scheduled_message";
    let target = match chat_arg(
        app,
        &acc,
        TOOL,
        "chat_id",
        &raw_arg(args, "chat_id"),
        PolicyAction::Write,
    )
    .await
    {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let reply = send_scheduled_body(&acc, args, &target).await?;
    Ok(reply)
}

async fn send_scheduled_body(
    acc: &Account,
    args: &Args,
    target: &Target,
) -> Result<String, ToolError> {
    const TOOL: &str = "send_scheduled_message";
    let message: String = args.get("message")?;
    let parse_mode: Option<String> = args.get("parse_mode")?;
    let topic_id = opt_int(args, "topic_id")?;
    let silent: bool = args.get("silent")?;
    if let Some(pm) = parse_mode.as_deref().filter(|p| !p.is_empty())
        && is_rich_parse_mode(&strconv::lower(pm))
    {
        return Ok(format!(
            "Error: parse_mode='{pm}' is not supported for scheduled messages. Use 'md', 'html' or \
             'plain'."
        ));
    }
    let (ts, text) = schedule_arg(&raw_arg(args, "schedule_date"));
    let schedule = match ts {
        Some(ts) => ScheduleDate::Timestamp(ts),
        None => ScheduleDate::Text(&text),
    };
    let dt = match parse_schedule_date(&schedule, now_utc()) {
        Ok(dt) => dt,
        Err(msg) => return Ok(msg),
    };
    let entity = match resolve_entity(acc, target).await {
        Ok(e) => e,
        Err(e) => return Ok(error_reply(TOOL, &e)),
    };
    let result = async {
        let mode = match parse_mode.as_deref() {
            None => Some(ParseMode::Markdown),
            Some(p) if strconv::lower(p) == "plain" => None,
            Some(p) => explicit_parse_mode(Some(p))?,
        };
        let Ok(schedule) = i32::try_from(dt.msg_timestamp()) else {
            return Ok(generic_error(TOOL));
        };
        let reply_to = match topic_id.filter(|t| *t != 0).map(|t| tl_int(t, TOOL)) {
            Some(Ok(t)) => Some(t),
            Some(Err(reply)) => return Ok(reply),
            None => None,
        };
        let (text, entities) = parse_text(acc, &message, mode).await?;
        let opts = SendOptions {
            entities,
            reply_to,
            silent,
            schedule: Some(schedule),
            ..SendOptions::default()
        };
        let id = match acc
            .client
            .send_message(peer_ref_of(&entity), &text, opts)
            .await
        {
            Ok(m) => m.id().to_string(),
            Err(ResolveError::NotFound(m)) if m == SENT_NOT_FOUND => "None".to_owned(),
            Err(e) => return Err(e),
        };
        Ok(format!(
            "Scheduled message {id} for {} in chat {target}.",
            dt.isoformat()
        ))
    }
    .await;
    Ok(result.unwrap_or_else(|e| error_reply(TOOL, &e)))
}

async fn edit_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        edit_message_on(app, acc, &args)
    })
    .await
}

async fn edit_message_on(app: &App, acc: Arc<Account>, args: &Args) -> Result<String, ToolError> {
    const TOOL: &str = "edit_message";
    let target = match chat_arg(
        app,
        &acc,
        TOOL,
        "chat_id",
        &raw_arg(args, "chat_id"),
        PolicyAction::Write,
    )
    .await
    {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let reply = edit_message_body(&acc, args, &target).await?;
    Ok(reply)
}

/// The reply when an edit would not change the message.
fn not_modified(message_id: i64) -> String {
    format!("Message {message_id} not modified: the new text is the same as the current one.")
}

async fn edit_message_body(
    acc: &Account,
    args: &Args,
    target: &Target,
) -> Result<String, ToolError> {
    const TOOL: &str = "edit_message";
    let message_id: i64 = args.get("message_id")?;
    let new_text: String = args.get("new_text")?;
    let parse_mode: Option<String> = args.get("parse_mode")?;
    let format_date: Option<String> = args.get("format_date")?;
    let custom_emojis = custom_emojis_arg(args);
    let no_webpage: bool = args.get("no_link_preview")?;
    let result = async {
        let entity = resolve_entity(acc, target).await?;
        if let Some(conflict) = plain_text_conflict(
            parse_mode.as_deref(),
            format_date.as_deref(),
            custom_emojis.is_some(),
        ) {
            return Ok(format!("Error: {conflict}"));
        }
        if let Some(mode) = parse_mode
            .as_deref()
            .map(strconv::lower)
            .filter(|m| is_rich_parse_mode(m))
        {
            return edit_rich(
                acc,
                input_of(&entity)?,
                message_id,
                &new_text,
                &mode,
                no_webpage,
            )
            .await;
        }
        if format_date.as_deref().is_some_and(|f| !f.is_empty()) || custom_emojis.is_some() {
            let entities = match plain_entities(&new_text, format_date.as_deref(), custom_emojis) {
                Ok(e) => e,
                Err(PlainError::Reply(r)) => return Ok(format!("Error: {r}")),
                Err(PlainError::Generic) => return Ok(generic_error(TOOL)),
            };
            let id = match tl_int(message_id, TOOL) {
                Ok(id) => id,
                Err(reply) => return Ok(reply),
            };
            let mut req = edit_request(input_of(&entity)?, id, &new_text);
            req.entities = Some(entities);
            req.no_webpage = no_webpage;
            let result = acc.client.invoke(&req).await?;
            acc.client.feed_own_updates(&result);
            return Ok(format!("Message {message_id} edited."));
        }
        let mode = match parse_mode.as_deref() {
            None => Some(ParseMode::Markdown),
            Some(p) => explicit_parse_mode(Some(p))?,
        };
        let id = match tl_int(message_id, TOOL) {
            Ok(id) => id,
            Err(reply) => return Ok(reply),
        };
        let (text, entities) = parse_text(acc, &new_text, mode).await?;
        acc.client
            .edit_message(peer_ref_of(&entity), id, &text, entities, !no_webpage)
            .await?;
        Ok(format!("Message {message_id} edited."))
    }
    .await;
    Ok(match result {
        Ok(r) => r,
        Err(ResolveError::Rpc(tg_client::Error::Rpc(r))) if r.message == "MESSAGE_NOT_MODIFIED" => {
            not_modified(message_id)
        }
        Err(e) => error_reply(TOOL, &e),
    })
}

async fn get_send_as(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| {
        get_send_as_on(app, acc, &args)
    })
    .await
}

async fn get_send_as_on(app: &App, acc: Arc<Account>, args: &Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_send_as";
    let target = match chat_arg(
        app,
        &acc,
        TOOL,
        "chat_id",
        &raw_arg(args, "chat_id"),
        PolicyAction::Read,
    )
    .await
    {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let result = async {
        let entity = resolve_entity(&acc, &target).await?;
        let peer = input_of(&entity)?;
        let answer = acc
            .client
            .invoke(&functions::channels::GetSendAs {
                for_paid_reactions: false,
                for_live_stories: false,
                peer,
            })
            .await?;
        let enums::channels::SendAsPeers::SendAsPeers(res) = answer else {
            return Ok(format_tool_result(Vec::new(), None));
        };
        let entities = entity_map(&res.users, &res.chats);
        let mut records = Vec::with_capacity(res.peers.len());
        for allowed in &res.peers {
            let enums::SendAsPeer::SendAsPeer(allowed) = allowed else {
                continue;
            };
            let Some(peer_id) = marked_peer_id(&allowed.peer) else {
                continue;
            };
            let entity = entities.get(&peer_id);
            let title = match entity {
                Some(e @ Entity::Chat(_)) => tg_client::dialogs::display_name(e),
                _ => String::new(),
            };
            let name = if title.is_empty() {
                peer_person_name(entity)
            } else {
                title
            };
            records.push(json!({
                "id": peer_id,
                "name": sanitize_name(&name),
                "premium_required": allowed.premium_required,
            }));
        }
        Ok::<_, ResolveError>(format_tool_result(records, None))
    }
    .await;
    Ok(result.unwrap_or_else(|e| match &e {
        // Telegram answers PEER_ID_INVALID for every chat without send-as identities.
        ResolveError::Rpc(tg_client::Error::Rpc(r)) if r.message == "PEER_ID_INVALID" => {
            NO_SEND_AS.to_owned()
        }
        _ => error_reply(TOOL, &e),
    }))
}

/// The reply for a chat that offers no send-as identities.
const NO_SEND_AS: &str = "Error: This chat has no send-as identities. Telegram offers them in \
    supergroups and channels where you may post as one of your channels, such as public groups \
    and discussion groups.";

async fn set_default_send_as(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        set_default_send_as_on(app, acc, &args)
    })
    .await
}

async fn set_default_send_as_on(
    app: &App,
    acc: Arc<Account>,
    args: &Args,
) -> Result<String, ToolError> {
    const TOOL: &str = "set_default_send_as";
    let chat = match chat_arg(
        app,
        &acc,
        TOOL,
        "chat_id",
        &raw_arg(args, "chat_id"),
        PolicyAction::Write,
    )
    .await
    {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let send_as = match validate_target(
        app,
        Some(&acc),
        TOOL,
        "send_as",
        &raw_arg(args, "send_as"),
        PolicyAction::Write,
    )
    .await
    {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let result = async {
        let peer = input_of(&resolve_entity(&acc, &chat).await?)?;
        if !matches!(peer, enums::InputPeer::Channel(_)) {
            return Ok(format!(
                "Error: Chat {chat} has no send-as choice: Telegram offers it only in supergroups. \
                 Nothing changed."
            ));
        }
        let sender = input_of(&resolve_entity(&acc, &send_as).await?)?;
        let label = if matches!(sender, enums::InputPeer::InputPeerSelf) {
            SEND_AS_SELF_LABEL.to_owned()
        } else {
            send_as.to_string()
        };
        acc.client
            .invoke(&functions::messages::SaveDefaultSendAs {
                peer,
                send_as: sender,
            })
            .await?;
        Ok(format!("Default sender in chat {chat} set to {label}."))
    }
    .await;
    let reply = match result {
        Ok(r) => r,
        Err(ResolveError::Rpc(tg_client::Error::Rpc(r))) if r.message == "SEND_AS_PEER_INVALID" => {
            format!(
                "Error: Telegram refused {send_as} as the sender in chat {chat}: this account \
                 cannot post as it there. Call get_send_as to list the allowed senders. Nothing \
                 changed."
            )
        }
        Err(ResolveError::Rpc(tg_client::Error::Rpc(r))) if is_premium_rpc_error(&r.message) => {
            format!(
                "Error: Posting as {send_as} in chat {chat} requires Telegram Premium on this \
                 account. Nothing changed."
            )
        }
        Err(e) => error_reply(TOOL, &e),
    };
    Ok(reply)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    fn entities(
        text: &str,
        fd: Option<&str>,
        emojis: &Value,
    ) -> Result<Vec<enums::MessageEntity>, PlainError> {
        plain_entities_at(text, fd, emojis.as_array().map(Vec::as_slice), || 2026)
    }

    #[test]
    fn conflicts() {
        assert_eq!(plain_text_conflict(None, Some("13/09"), true), None);
        assert_eq!(plain_text_conflict(Some(""), Some("13/09"), true), None);
        assert_eq!(
            plain_text_conflict(Some("md"), None, true),
            Some("custom_emojis needs plain-text messages (leave parse_mode unset).")
        );
        assert_eq!(
            plain_text_conflict(Some("html"), Some("13/09"), false),
            Some("format_date needs plain-text messages (leave parse_mode unset).")
        );
        assert_eq!(plain_text_conflict(Some("html"), Some(""), false), None);
    }

    #[test]
    fn date_chips() {
        let e = entities("Meet 😀 13/09 17:00 ok", Some("13/09 17:00"), &Value::Null).unwrap();
        let enums::MessageEntity::FormattedDate(d) = &e[0] else {
            panic!("wrong entity");
        };
        assert_eq!((d.offset, d.length), (8, 11));
        assert!(d.short_date && !d.long_date && d.short_time);
        // 2026-09-13 17:00 in the local time zone (1_789_318_800 is the UTC reading).
        assert_eq!(
            i64::from(d.date),
            local_timestamp(2026, 9, 13, 17, 0).unwrap_or(1_789_318_800)
        );
        let e = entities("on 01/02/2027", Some("01/02/2027"), &Value::Null).unwrap();
        let enums::MessageEntity::FormattedDate(d) = &e[0] else {
            panic!("wrong entity");
        };
        assert!(d.long_date && !d.short_date && !d.short_time);
        assert_eq!(
            i64::from(d.date),
            local_timestamp(2027, 2, 1, 0, 0).unwrap_or(1_801_440_000)
        );
        assert_eq!(
            entities("x", Some("13/09"), &Value::Null),
            Err(PlainError::Reply(
                "format_date '13/09' was not found in the message text.".into()
            ))
        );
        assert_eq!(
            entities("a 13-09 b", Some("13-09"), &Value::Null),
            Err(PlainError::Reply(
                "format_date '13-09' must look like 13/09, 13/09/2026 or 13/09 17:00.".into()
            ))
        );
        assert_eq!(
            entities("a 1/2 3:4 5 b", Some("1/2 3:4 5"), &Value::Null),
            Err(PlainError::Reply(
                "format_date '1/2 3:4 5' must look like 13/09, 13/09/2026 or 13/09 17:00.".into()
            ))
        );
        assert_eq!(
            entities("a 31/02 b", Some("31/02"), &Value::Null),
            Err(PlainError::Reply(
                "format_date '31/02' is not a valid date.".into()
            ))
        );
        assert_eq!(
            entities("a ²/02 b", Some("²/02"), &Value::Null),
            Err(PlainError::Reply(
                "format_date '²/02' is not a valid date.".into()
            ))
        );
        assert_eq!(
            entities("a 1/2/99999999999 b", Some("1/2/99999999999"), &Value::Null),
            Err(PlainError::Generic)
        );
        assert_eq!(
            entities("a   b", Some(" "), &Value::Null),
            Err(PlainError::Generic)
        );
    }

    #[test]
    fn emoji_shapes() {
        assert!(looks_like_emoji(&chars("🍷")));
        assert!(looks_like_emoji(&chars("👍🏽")));
        assert!(looks_like_emoji(&chars("🇺🇦")));
        assert!(looks_like_emoji(&chars("1️⃣")));
        assert!(looks_like_emoji(&chars("ℹ️")));
        assert!(!looks_like_emoji(&chars("🇺")));
        assert!(!looks_like_emoji(&chars("a🍷")));
        assert!(!looks_like_emoji(&chars("🍷 ")));
        assert!(!looks_like_emoji(&chars("#")));
        assert!(!looks_like_emoji(&chars("№")));
        assert!(!looks_like_emoji(&chars("\u{200d}🍷")));
        assert!(!looks_like_emoji(&chars("🍷\u{200d}")));
        assert!(!looks_like_emoji(&chars("")));
    }

    #[test]
    fn custom_emoji_entities() {
        let items = json!([{"emoji": "👍", "id": "5368324170671202286"}]);
        let e = entities("😀👍 and 👍🏽 and 👍", None, &items).unwrap();
        let offsets: Vec<(i32, i32, i64)> = e
            .iter()
            .map(|e| match e {
                enums::MessageEntity::CustomEmoji(c) => (c.offset, c.length, c.document_id),
                _ => panic!("wrong entity"),
            })
            .collect();
        assert_eq!(
            offsets,
            vec![
                (2, 2, 5_368_324_170_671_202_286),
                (18, 2, 5_368_324_170_671_202_286)
            ]
        );
        // The second flag of a pair is not a standalone flag.
        let flags = json!([{"emoji": "🇦🇺", "id": 7}]);
        let e = entities("🇺🇦🇺🇦", None, &flags);
        assert!(matches!(e, Err(PlainError::Reply(_))));
        assert_eq!(
            entities("👍", None, &json!([{"emoji": "👍"}])),
            Err(PlainError::Reply(format!(
                "Each custom_emojis entry must be {CUSTOM_EMOJI_SHAPE}."
            )))
        );
        assert_eq!(
            entities("👍", None, &json!([{"emoji": "ab", "id": 1}])),
            Err(PlainError::Reply(
                "custom_emojis emoji 'ab' must be the fallback emoji alone, without text or \
                 spaces."
                    .into()
            ))
        );
        assert_eq!(
            entities("👍", None, &json!([{"emoji": "👍", "id": true}])),
            Err(PlainError::Reply(
                "custom_emojis id True must be a positive 64-bit integer (an int or a string \
                 of digits)."
                    .into()
            ))
        );
        assert_eq!(
            entities(
                "👍",
                None,
                &json!([{"emoji": "👍", "id": "9223372036854775808"}])
            ),
            Err(PlainError::Reply(
                "custom_emojis id '9223372036854775808' must be a positive 64-bit integer (an \
                 int or a string of digits)."
                    .into()
            ))
        );
        assert_eq!(
            entities("🍷", None, &json!([{"emoji": "👍", "id": 1}])),
            Err(PlainError::Reply(
                "custom_emojis emoji '👍' was not found as a standalone emoji in the message \
                 text (it may appear only inside a longer emoji such as 👍🏽)."
                    .into()
            ))
        );
        assert_eq!(
            entities(
                "13/09👍",
                Some("13/09👍"),
                &json!([{"emoji": "👍", "id": 1}])
            ),
            Err(PlainError::Reply(
                "format_date '13/09👍' must look like 13/09, 13/09/2026 or 13/09 17:00.".into()
            ))
        );
        assert_eq!(
            entities("x 1/2 y", Some("1/2"), &json!([])).map(|e| e.len()),
            Ok(1)
        );
    }

    #[test]
    fn overlap() {
        // "👍1/2" with format_date "👍1/2"-free text: make the chip contain the emoji.
        let items = json!([{"emoji": "1️⃣", "id": 3}]);
        assert_eq!(
            entities("a 1️⃣1/2 b", Some("1/2"), &items).map(|e| e.len()),
            Ok(2)
        );
        let items = json!([{"emoji": "🍷", "id": 3}]);
        let err = entities("🍷 1/2", Some("🍷 1/2"), &items);
        // The first token "🍷" is not a date.
        assert!(matches!(err, Err(PlainError::Reply(_))));
    }

    #[test]
    fn sent_ids() {
        let short =
            enums::Updates::UpdateShortSentMessage(Box::new(types::UpdateShortSentMessage {
                out: true,
                id: 42,
                pts: 1,
                pts_count: 1,
                date: 0,
                media: None,
                entities: None,
                ttl_period: None,
            }));
        assert_eq!(first_sent_message_id(&short), Some(42));
        assert_eq!(
            append_first_sent_message_id("Poll sent.", &short),
            "Poll sent.\nMessageIDs: [42]"
        );
        assert_eq!(
            append_first_sent_message_id("x", &enums::Updates::TooLong),
            "x\nMessageIDs: [null]"
        );
        assert_eq!(sent_result(None), "Message sent successfully.");
        assert_eq!(
            sent_result(Some(7)),
            "Message sent successfully. message_id=7"
        );
    }

    #[test]
    fn send_extras() {
        let extras = SendExtras {
            no_webpage: true,
            noforwards: true,
            schedule: opt_schedule(&json!(1_893_456_000_i64)).unwrap(),
            send_as: Some(enums::InputPeer::InputPeerSelf),
        };
        let mut req = send_request(enums::InputPeer::Empty, "hi");
        extras.apply(&mut req);
        assert!(req.no_webpage && req.noforwards);
        assert_eq!(req.schedule_date, Some(1_893_456_000));
        assert_eq!(req.send_as, Some(enums::InputPeer::InputPeerSelf));
        assert_eq!(
            extras.reply(Some(9)),
            "Message scheduled for 2030-01-01T00:00:00+00:00. message_id=9"
        );
        let plain = SendExtras::default();
        let mut req = send_request(enums::InputPeer::Empty, "hi");
        plain.apply(&mut req);
        assert!(!req.no_webpage && !req.noforwards);
        assert_eq!((req.schedule_date, req.send_as), (None, None));
        assert_eq!(
            plain.reply(Some(9)),
            "Message sent successfully. message_id=9"
        );
        assert_eq!(opt_schedule(&Value::Null), Ok(None));
        assert!(opt_schedule(&json!("2001-01-01T00:00:00")).is_err());
        assert!(opt_schedule(&json!("soon")).is_err());
    }

    #[test]
    fn civil() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert!(current_year() >= 2026);
        assert!(random_id() >= 0);
    }
}
