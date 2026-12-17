//! Message keyboards (the `Keyboard` model) and the tools `list_inline_buttons` and
//! `press_inline_button`.

use serde_json::{Map, Value, json};
use tg_client::{Entity, IterParams, Message, PeerRef, ResolveError};
use tg_core::errors::{CodePrefix, Failure, format_error};
use tg_core::policy::PolicyAction;
use tg_core::sanitize::{format_tool_result, sanitize_user_content};
use tg_core::strconv;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::common::{chat_arg, raw_arg};
use crate::app::{App, Target, account_arg, error_reply, resolve_entity, with_account};
use crate::runtime::Account;

/// Registers the tools of this file.
pub(super) fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("list_inline_buttons", list_inline_buttons)?;
    reg.register("press_inline_button", press_inline_button)?;
    Ok(())
}

/// Keyboard kind of an inline keyboard (under the message).
const INLINE_KEYBOARD: &str = "inline";
/// Keyboard kind of a reply keyboard (the user's keyboard).
const REPLY_KEYBOARD: &str = "reply";
/// Kinds whose press is a callback query to the bot.
const CALLBACK_KINDS: [&str; 2] = ["callback", "game"];
/// Kinds that open a URL.
const URL_KINDS: [&str; 4] = ["url", "url_auth", "web_view", "web_app"];
/// Longest user text (label, query, copy text) kept in a button record.
const TEXT_LIMIT: usize = 256;
/// Recent messages searched for a message whose fetch by id came without its keyboard.
const KEYBOARD_HISTORY_LIMIT: i64 = 30;

/// The raw button of either keyboard.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RawButton<'a> {
    /// A button under the message.
    Inline(&'a types::KeyboardInlineButton),
    /// A button of the user's reply keyboard.
    Reply(&'a types::KeyboardButton),
}

/// One button of a message keyboard: its place, what pressing it does and the raw button.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Button<'a> {
    /// Position among all buttons.
    pub(crate) index: usize,
    /// Row.
    pub(crate) row: usize,
    /// Column.
    pub(crate) col: usize,
    /// What pressing it does (`callback`, `url`, `text`, ..., or `unknown`).
    pub(crate) kind: &'static str,
    /// The raw button.
    pub(crate) raw: RawButton<'a>,
}

/// The kind of an inline button type, with its TL class name for `unknown` ones.
fn inline_kind(t: &enums::InlineButtonType) -> (&'static str, &'static str) {
    use enums::InlineButtonType as T;
    match t {
        T::Url(_) => ("url", "InlineButtonTypeUrl"),
        T::UrlAuth(_) => ("url_auth", "InlineButtonTypeUrlAuth"),
        T::InputInlineButtonTypeUrlAuth(_) => ("unknown", "InputInlineButtonTypeUrlAuth"),
        T::WebView(_) => ("web_view", "InlineButtonTypeWebView"),
        T::Callback(_) => ("callback", "InlineButtonTypeCallback"),
        T::Game => ("game", "InlineButtonTypeGame"),
        T::Buy => ("buy", "InlineButtonTypeBuy"),
        T::SwitchInline(_) => ("switch_inline", "InlineButtonTypeSwitchInline"),
        T::UserProfile(_) => ("user_profile", "InlineButtonTypeUserProfile"),
        T::InputInlineButtonTypeUserProfile(_) => ("unknown", "InputInlineButtonTypeUserProfile"),
        T::Copy(_) => ("copy", "InlineButtonTypeCopy"),
        T::Disabled => ("disabled", "InlineButtonTypeDisabled"),
        _ => ("unknown", "InlineButtonType"),
    }
}

/// The kind of a reply-keyboard button type, with its TL class name.
fn reply_kind(t: &enums::ButtonType) -> (&'static str, &'static str) {
    use enums::ButtonType as T;
    match t {
        T::Default => ("text", "ButtonTypeDefault"),
        T::RequestPhone => ("request_phone", "ButtonTypeRequestPhone"),
        T::RequestGeoLocation => ("request_location", "ButtonTypeRequestGeoLocation"),
        T::RequestPoll(_) => ("request_poll", "ButtonTypeRequestPoll"),
        T::RequestPeer(_) => ("request_peer", "ButtonTypeRequestPeer"),
        T::InputButtonTypeRequestPeer(_) => ("unknown", "InputButtonTypeRequestPeer"),
        T::SimpleWebView(_) => ("web_app", "ButtonTypeSimpleWebView"),
        _ => ("unknown", "ButtonType"),
    }
}

impl<'a> Button<'a> {
    /// The button's label (may be empty).
    pub(crate) fn text(&self) -> &'a str {
        match self.raw {
            RawButton::Inline(b) => &b.text,
            RawButton::Reply(b) => &b.text,
        }
    }

    fn style(&self) -> Option<&'a enums::KeyboardButtonStyle> {
        match self.raw {
            RawButton::Inline(b) => b.style.as_ref(),
            RawButton::Reply(b) => b.style.as_ref(),
        }
    }

    fn type_name(&self) -> &'static str {
        match self.raw {
            RawButton::Inline(b) => inline_kind(&b.r#type).1,
            RawButton::Reply(b) => reply_kind(&b.r#type).1,
        }
    }

    /// The URL the button opens, if its type has one.
    fn url(&self) -> Option<&'a str> {
        use enums::InlineButtonType as T;
        match self.raw {
            RawButton::Inline(b) => match &b.r#type {
                T::Url(u) => Some(&u.url),
                T::UrlAuth(u) => Some(&u.url),
                T::InputInlineButtonTypeUrlAuth(u) => Some(&u.url),
                T::WebView(u) => Some(&u.url),
                _ => None,
            },
            RawButton::Reply(b) => match &b.r#type {
                enums::ButtonType::SimpleWebView(u) => Some(&u.url),
                _ => None,
            },
        }
    }

    /// The callback data, for a callback button.
    fn callback_data(&self) -> Option<&'a [u8]> {
        match self.raw {
            RawButton::Inline(b) => match &b.r#type {
                enums::InlineButtonType::Callback(c) => Some(&c.data),
                _ => None,
            },
            RawButton::Reply(_) => None,
        }
    }

    fn copy_text(&self) -> Option<&'a str> {
        match self.raw {
            RawButton::Inline(b) => match &b.r#type {
                enums::InlineButtonType::Copy(c) => Some(&c.copy_text),
                _ => None,
            },
            RawButton::Reply(_) => None,
        }
    }

    /// Whether a callback asks for the two-step verification password.
    pub(crate) fn requires_password(&self) -> bool {
        match self.raw {
            RawButton::Inline(b) => matches!(
                &b.r#type,
                enums::InlineButtonType::Callback(c) if c.requires_password
            ),
            RawButton::Reply(_) => false,
        }
    }

    /// The JSON record of the button, user text sanitized.
    pub(crate) fn record(&self) -> Map<String, Value> {
        let mut r = Map::new();
        r.insert("index".into(), json!(self.index));
        r.insert("row".into(), json!(self.row));
        r.insert("col".into(), json!(self.col));
        r.insert(
            "text".into(),
            json!(sanitize_or_no_text(self.text(), TEXT_LIMIT)),
        );
        r.insert("kind".into(), json!(self.kind));
        r.insert("has_callback".into(), json!(self.kind == "callback"));
        if let Some(url) = self.url().filter(|u| !u.is_empty()) {
            r.insert("url".into(), json!(url));
        }
        if self.kind == "callback" && self.requires_password() {
            r.insert("requires_password".into(), json!(true));
        }
        if let RawButton::Inline(b) = self.raw {
            match &b.r#type {
                enums::InlineButtonType::SwitchInline(s) => {
                    r.insert(
                        "query".into(),
                        json!(sanitize_user_content(Some(&s.query), TEXT_LIMIT, false)),
                    );
                    r.insert("same_peer".into(), json!(s.same_peer));
                }
                enums::InlineButtonType::Copy(c) => {
                    r.insert(
                        "copy_text".into(),
                        json!(sanitize_user_content(Some(&c.copy_text), TEXT_LIMIT, false)),
                    );
                }
                enums::InlineButtonType::UserProfile(u) => {
                    r.insert("user_id".into(), json!(u.user_id));
                }
                _ => {}
            }
        }
        if let RawButton::Reply(b) = self.raw
            && let enums::ButtonType::RequestPoll(p) = &b.r#type
            && let Some(quiz) = p.quiz
        {
            r.insert("quiz".into(), json!(quiz));
        }
        if self.kind == "unknown" {
            r.insert("type".into(), json!(self.type_name()));
        }
        for (k, v) in style_fields(self.style()) {
            r.insert(k, v);
        }
        r
    }
}

/// The sanitized button text, `<no text>` when empty.
fn sanitize_or_no_text(text: &str, max: usize) -> String {
    let text = if text.is_empty() { "<no text>" } else { text };
    sanitize_user_content(Some(text), max, false)
}

/// The `style` and `icon_emoji_id` fields of a button style, when set.
fn style_fields(style: Option<&enums::KeyboardButtonStyle>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(enums::KeyboardButtonStyle::KeyboardButtonStyle(s)) = style else {
        return out;
    };
    let named = [
        (s.bg_primary, "primary"),
        (s.bg_danger, "danger"),
        (s.bg_success, "success"),
    ];
    if let Some((_, name)) = named.iter().find(|(on, _)| *on) {
        out.insert("style".into(), json!(name));
    }
    if let Some(icon) = s.icon.filter(|&i| i != 0) {
        out.insert("icon_emoji_id".into(), json!(icon.to_string()));
    }
    out
}

/// A message's keyboard: inline (under the message) or reply (the user's keyboard).
#[derive(Debug, Clone)]
pub(crate) struct Keyboard<'a> {
    /// `inline` or `reply`.
    pub(crate) kind: &'static str,
    /// Every button, row by row.
    pub(crate) buttons: Vec<Button<'a>>,
    /// The reply keyboard markup, for its placeholder and `single_use`.
    reply_markup: Option<&'a types::ReplyKeyboardMarkup>,
}

impl Keyboard<'_> {
    /// Keyboard-level fields of a tool result.
    pub(crate) fn metadata(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("keyboard".into(), json!(self.kind));
        if let Some(m) = self.reply_markup {
            if let Some(p) = m.placeholder.as_deref().filter(|p| !p.is_empty()) {
                out.insert(
                    "placeholder".into(),
                    json!(sanitize_user_content(Some(p), TEXT_LIMIT, false)),
                );
            }
            out.insert("single_use".into(), json!(m.single_use));
        }
        out
    }
}

/// The message's inline or reply keyboard, `None` when it has no buttons to show (no markup,
/// a markup that only hides the keyboard or forces a reply, or empty rows).
pub(crate) fn keyboard_of(msg: &types::Message) -> Option<Keyboard<'_>> {
    let mut buttons = Vec::new();
    let (keyboard, reply_markup) = match msg.reply_markup.as_ref()? {
        enums::ReplyMarkup::ReplyInlineMarkup(m) => {
            for (row, r) in m.rows.iter().enumerate() {
                let enums::KeyboardInlineButtonRow::KeyboardInlineButtonRow(r) = r else {
                    continue;
                };
                for (col, b) in r.buttons.iter().enumerate() {
                    let enums::KeyboardInlineButton::KeyboardInlineButton(b) = b else {
                        continue;
                    };
                    let kind = inline_kind(&b.r#type).0;
                    let index = buttons.len();
                    buttons.push(Button {
                        index,
                        row,
                        col,
                        kind,
                        raw: RawButton::Inline(b),
                    });
                }
            }
            (INLINE_KEYBOARD, None)
        }
        enums::ReplyMarkup::ReplyKeyboardMarkup(m) => {
            for (row, r) in m.rows.iter().enumerate() {
                let enums::KeyboardButtonRow::KeyboardButtonRow(r) = r else {
                    continue;
                };
                for (col, b) in r.buttons.iter().enumerate() {
                    let enums::KeyboardButton::KeyboardButton(b) = b else {
                        continue;
                    };
                    let kind = reply_kind(&b.r#type).0;
                    let index = buttons.len();
                    buttons.push(Button {
                        index,
                        row,
                        col,
                        kind,
                        raw: RawButton::Reply(b),
                    });
                }
            }
            (REPLY_KEYBOARD, Some(&**m))
        }
        _ => return None,
    };
    if buttons.is_empty() {
        return None;
    }
    Some(Keyboard {
        kind: keyboard,
        buttons,
        reply_markup,
    })
}

/// [`keyboard_of`] for a client message (service messages have none).
pub(crate) fn message_keyboard(msg: &Message) -> Option<Keyboard<'_>> {
    msg.as_message().and_then(keyboard_of)
}

/// Picks a button by text (case-insensitive, trimmed) or else by index; `Err` is the reply.
fn choose_button<'k, 'a>(
    buttons: &'k [Button<'a>],
    button_text: Option<&str>,
    button_index: Option<i64>,
) -> Result<&'k Button<'a>, String> {
    if let Some(text) = button_text.filter(|t| !t.is_empty()) {
        let wanted = strconv::lower(strconv::strip(text));
        if let Some(b) = buttons
            .iter()
            .find(|b| strconv::lower(strconv::strip(b.text())) == wanted)
        {
            return Ok(b);
        }
    }
    if let Some(index) = button_index {
        let len = i64::try_from(buttons.len()).unwrap_or(i64::MAX);
        let found = usize::try_from(index)
            .ok()
            .filter(|_| index < len)
            .and_then(|i| buttons.get(i));
        return found.ok_or_else(|| {
            format!(
                "Error: button_index out of range. Valid indices: 0-{}.",
                len.saturating_sub(1)
            )
        });
    }
    let available = buttons
        .iter()
        .map(|b| format!("[{}] {}", b.index, sanitize_or_no_text(b.text(), 64)))
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "Error: Button not found. Available buttons: {available}"
    ))
}

/// Why the tool does not press the button, `None` for a callback.
fn unpressable_reason(button: &Button<'_>) -> Option<String> {
    if URL_KINDS.contains(&button.kind) {
        return Some(format!(
            "Error: Selected button opens a URL instead of sending a callback: {}",
            button.url().unwrap_or("")
        ));
    }
    if button.kind == "copy" {
        let copy = sanitize_user_content(button.copy_text(), 256, false);
        return Some(format!(
            "Error: Selected button copies text instead of sending a callback: {copy}"
        ));
    }
    if button.kind == "text" {
        return Some(
            "Error: Selected button is on a reply keyboard: pressing it sends its text as a \
             message. Use send_message with the button text instead."
                .to_owned(),
        );
    }
    if button.kind == "callback" && button.requires_password() {
        return Some(
            "Error: Selected button asks for the account's two-step verification password, which \
             this tool does not send. Press it in a Telegram app."
                .to_owned(),
        );
    }
    if !CALLBACK_KINDS.contains(&button.kind) {
        return Some(format!(
            "Error: Selected button ({}) does not send a callback to press.",
            button.kind
        ));
    }
    None
}

/// A parsed integer argument.
enum IntArg {
    /// Absent or null.
    None,
    /// A number.
    Int(i64),
    /// A number or digit string that does not fit (fails later).
    Unusable,
}

/// Reads an integer argument given as a number or a digit string; `Err` is the reply.
fn int_or_error(value: &Value, name: &str) -> Result<IntArg, String> {
    match value {
        Value::String(s) => {
            if strconv::is_digit_str(s) {
                Ok(strconv::parse_int(s)
                    .and_then(|i| i.as_i64())
                    .map_or(IntArg::Unusable, IntArg::Int))
            } else {
                Err(format!("Error: {name} must be an integer."))
            }
        }
        Value::Number(n) => Ok(n.as_i64().map_or(IntArg::Unusable, IntArg::Int)),
        _ => Ok(IntArg::None),
    }
}

/// The generic error reply for a failure that is not a Telegram error.
fn other_error(tool: &str) -> String {
    format_error(tool, &Failure::Other, CodePrefix::Auto, None, |_, _| {
        String::new()
    })
    .text
}

/// The message id as Telegram takes it; `Err` when it does not fit in a TL `int`.
fn message_id_arg(id: &IntArg) -> Result<Option<i32>, ()> {
    match id {
        IntArg::None => Ok(None),
        IntArg::Int(i) => i32::try_from(*i).map(Some).map_err(|_| ()),
        IntArg::Unusable => Err(()),
    }
}

/// The peer reference of a resolved entity.
fn peer_of(entity: &Entity) -> Result<PeerRef<'static>, ResolveError> {
    entity
        .peer()
        .map(|(kind, id)| PeerRef::Peer(kind, id))
        .ok_or_else(|| ResolveError::NotFound("Cannot get the input peer of the chat".into()))
}

/// The message `message_id` (or the latest of `limit` recent messages with buttons). The
/// message comes back even without a keyboard; `None` when there is no such message.
async fn keyboard_message(
    acc: &Account,
    peer: PeerRef<'_>,
    message_id: Option<i32>,
    limit: i64,
) -> Result<Option<Message>, ResolveError> {
    let c = &acc.client;
    let recent = |limit: i64| async move {
        let params = IterParams {
            limit: Some(limit),
            ..IterParams::default()
        };
        c.iter_messages(Some(peer), params).await?.collect().await
    };
    let Some(id) = message_id else {
        return Ok(recent(limit)
            .await?
            .into_iter()
            .find(|m| message_keyboard(m).is_some()));
    };
    let Some(msg) = c
        .get_messages_by_id(Some(peer), &[id])
        .await?
        .into_iter()
        .next()
        .flatten()
    else {
        return Ok(None);
    };
    if message_keyboard(&msg).is_some() {
        return Ok(Some(msg));
    }
    // A fetch by id sometimes comes without reply_markup (bot chats); the same message in
    // recent history still carries it.
    let same = recent(KEYBOARD_HISTORY_LIMIT)
        .await?
        .into_iter()
        .find(|m| m.id() == msg.id() && message_keyboard(m).is_some());
    Ok(Some(same.unwrap_or(msg)))
}

async fn list_inline_buttons(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| {
        let args = &args;
        async move { list_inline_buttons_on(app, &acc, args).await }
    })
    .await
}

async fn list_inline_buttons_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const TOOL: &str = "list_inline_buttons";
    let target = match chat_arg(
        app,
        acc,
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
    let message_id = match int_or_error(&raw_arg(args, "message_id"), "message_id") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let limit = args.get::<Option<i64>>("limit")?.unwrap_or(20);
    let Ok(message_id) = message_id_arg(&message_id) else {
        return Ok(other_error(TOOL));
    };
    let run = async {
        let entity = resolve_entity(acc, &target).await?;
        let peer = peer_of(&entity)?;
        keyboard_message(acc, peer, message_id, limit).await
    };
    let msg = match run.await {
        Ok(Some(m)) => m,
        Ok(None) => return Ok("No message with inline buttons found.".to_owned()),
        Err(e) => return Ok(error_reply(TOOL, &e)),
    };
    let Some(keyboard) = message_keyboard(&msg) else {
        return Ok(format!(
            "Message {} does not contain inline buttons.",
            msg.id()
        ));
    };
    let records = keyboard
        .buttons
        .iter()
        .map(|b| Value::Object(b.record()))
        .collect();
    let mut meta = Map::new();
    meta.insert("message_id".into(), json!(msg.id()));
    meta.insert("date".into(), json!(isoformat_utc(i64::from(msg.date()))));
    for (k, v) in keyboard.metadata() {
        meta.insert(k, v);
    }
    Ok(format_tool_result(records, Some(meta)))
}

async fn press_inline_button(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        let args = &args;
        async move { press_inline_button_on(app, &acc, args).await }
    })
    .await
}

async fn press_inline_button_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const TOOL: &str = "press_inline_button";
    let target = match chat_arg(
        app,
        acc,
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
    let reply = press(acc, &target, args).await;
    Ok(reply)
}

async fn press(acc: &Account, target: &Target, args: &Args) -> String {
    const TOOL: &str = "press_inline_button";
    let button_text = raw_arg(args, "button_text");
    let button_text = button_text.as_str();
    let raw_index = raw_arg(args, "button_index");
    if button_text.is_none() && raw_index.is_null() {
        return "Error: Provide button_text or button_index to choose a button.".to_owned();
    }
    let message_id = match int_or_error(&raw_arg(args, "message_id"), "message_id") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let button_index = match int_or_error(&raw_index, "button_index") {
        Ok(IntArg::None) => None,
        Ok(IntArg::Int(i)) => Some(i),
        Ok(IntArg::Unusable) => return other_error(TOOL),
        Err(e) => return e,
    };
    let Ok(message_id) = message_id_arg(&message_id) else {
        return other_error(TOOL);
    };
    let run = async {
        let entity = resolve_entity(acc, target).await?;
        let peer = peer_of(&entity)?;
        let msg = keyboard_message(acc, peer, message_id, 20).await?;
        Ok::<_, ResolveError>((entity, msg))
    };
    let (entity, msg) = match run.await {
        Ok((e, Some(m))) => (e, m),
        Ok((_, None)) => {
            return "Error: No message with inline buttons found. Specify message_id to \
                    target a specific message."
                .to_owned();
        }
        Err(e) => return error_reply(TOOL, &e),
    };
    let Some(keyboard) = message_keyboard(&msg) else {
        return format!(
            "Error: Message {} does not contain inline buttons.",
            msg.id()
        );
    };
    let button = match choose_button(&keyboard.buttons, button_text, button_index) {
        Ok(b) => b,
        Err(e) => return e,
    };
    if let Some(reason) = unpressable_reason(button) {
        return reason;
    }
    let Some(peer) = entity.input_peer() else {
        return other_error(TOOL);
    };
    let game = button.kind == "game";
    let request = functions::messages::GetBotCallbackAnswer {
        game,
        peer,
        msg_id: msg.id(),
        data: if game {
            None
        } else {
            button.callback_data().map(<[u8]>::to_vec)
        },
        password: None,
    };
    match acc.client.invoke(&request).await {
        Ok(enums::messages::BotCallbackAnswer::BotCallbackAnswer(a)) => answer_result(&a),
        Ok(_) => other_error(TOOL),
        Err(e) => {
            pressed_error(&e, msg.id()).unwrap_or_else(|| error_reply(TOOL, &ResolveError::Rpc(e)))
        }
    }
}

/// The replies for the press errors that get a specific message.
fn pressed_error(e: &tg_client::Error, message_id: i32) -> Option<String> {
    let rpc = e.rpc()?;
    let class = tl_api::errors::classify(rpc.code, &rpc.message).class_name;
    match class {
        "BotResponseTimeoutError" => Some(
            "Error: The bot did not answer the button press in time. The press may still have \
             reached it: check the chat before pressing again."
                .to_owned(),
        ),
        "DataInvalidError" => Some(
            "Error: Telegram refused the button's data; the keyboard has probably changed. Call \
             list_inline_buttons again."
                .to_owned(),
        ),
        "MessageIdInvalidError" => Some(format!(
            "Error: Message {message_id} is no longer in this chat."
        )),
        _ => None,
    }
}

/// The JSON reply for the bot's answer.
fn answer_result(a: &types::messages::BotCallbackAnswer) -> String {
    let mut response = a
        .message
        .as_deref()
        .filter(|m| !m.is_empty())
        .map(|m| sanitize_user_content(Some(m), 1024, false));
    if let Some(r) = response.as_mut()
        && a.alert
    {
        r.push_str(" Telegram displayed an alert to the user.");
    }
    let mut meta = Map::new();
    meta.insert(
        "response".into(),
        json!(response.unwrap_or_else(|| "Button pressed successfully.".to_owned())),
    );
    meta.insert("alert".into(), json!(a.alert));
    if let Some(url) = a.url.as_deref().filter(|u| !u.is_empty()) {
        meta.insert("url".into(), json!(url));
    }
    tg_core::json::dumps_value(&serde_json::Value::Object(meta))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn inline(text: &str, t: enums::InlineButtonType) -> enums::KeyboardInlineButton {
        enums::KeyboardInlineButton::KeyboardInlineButton(Box::new(types::KeyboardInlineButton {
            style: None,
            text: text.into(),
            r#type: t,
        }))
    }

    fn message(markup: Option<enums::ReplyMarkup>) -> types::Message {
        let mut m = types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: false,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id: 7,
            from_id: None,
            from_boosts_applied: None,
            from_rank: None,
            peer_id: enums::Peer::User(Box::new(types::PeerUser { user_id: 1 })),
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            guestchat_via_from: None,
            reply_to: None,
            date: 0,
            message: String::new(),
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        };
        m.reply_markup = markup;
        m
    }

    fn inline_markup(rows: Vec<Vec<enums::KeyboardInlineButton>>) -> enums::ReplyMarkup {
        enums::ReplyMarkup::ReplyInlineMarkup(Box::new(types::ReplyInlineMarkup {
            force_reply: false,
            rows: rows
                .into_iter()
                .map(|buttons| {
                    enums::KeyboardInlineButtonRow::KeyboardInlineButtonRow(Box::new(
                        types::KeyboardInlineButtonRow { buttons },
                    ))
                })
                .collect(),
        }))
    }

    #[test]
    fn records_and_choice() {
        let cb = enums::InlineButtonType::Callback(Box::new(types::InlineButtonTypeCallback {
            requires_password: true,
            data: vec![1],
        }));
        let url = enums::InlineButtonType::Url(Box::new(types::InlineButtonTypeUrl {
            url: "https://x.test".into(),
        }));
        let msg = message(Some(inline_markup(vec![
            vec![inline("  Yes ", cb), inline("", url)],
            vec![inline("G", enums::InlineButtonType::Game)],
        ])));
        let kb = keyboard_of(&msg).unwrap();
        assert_eq!(kb.kind, "inline");
        assert_eq!(
            tg_core::json::dumps_value(&Value::Object(kb.buttons[0].record())),
            r#"{"index": 0, "row": 0, "col": 0, "text": "Yes", "kind": "callback", "has_callback": true, "requires_password": true}"#
        );
        assert_eq!(
            tg_core::json::dumps_value(&Value::Object(kb.buttons[1].record())),
            r#"{"index": 1, "row": 0, "col": 1, "text": "<no text>", "kind": "url", "has_callback": false, "url": "https://x.test"}"#
        );
        assert_eq!(kb.buttons[2].row, 1);
        assert_eq!(
            choose_button(&kb.buttons, Some("yes"), None).unwrap().index,
            0
        );
        assert_eq!(
            choose_button(&kb.buttons, Some("nope"), Some(5)).unwrap_err(),
            "Error: button_index out of range. Valid indices: 0-2."
        );
        assert_eq!(
            choose_button(&kb.buttons, Some(""), None).unwrap_err(),
            "Error: Button not found. Available buttons: [0] Yes, [1] <no text>, [2] G"
        );
        assert!(
            unpressable_reason(&kb.buttons[0])
                .unwrap()
                .starts_with("Error: Selected button asks")
        );
        assert_eq!(
            unpressable_reason(&kb.buttons[1]).unwrap(),
            "Error: Selected button opens a URL instead of sending a callback: https://x.test"
        );
        assert!(unpressable_reason(&kb.buttons[2]).is_none());
        assert!(keyboard_of(&message(None)).is_none());
        assert!(keyboard_of(&message(Some(inline_markup(vec![vec![]])))).is_none());
    }

    #[test]
    fn reply_keyboard_and_style() {
        let b = enums::KeyboardButton::KeyboardButton(Box::new(types::KeyboardButton {
            style: Some(enums::KeyboardButtonStyle::KeyboardButtonStyle(Box::new(
                types::KeyboardButtonStyle {
                    bg_primary: false,
                    bg_danger: true,
                    bg_success: true,
                    icon: Some(5),
                },
            ))),
            text: "Hi".into(),
            r#type: enums::ButtonType::Default,
        }));
        let markup =
            enums::ReplyMarkup::ReplyKeyboardMarkup(Box::new(types::ReplyKeyboardMarkup {
                resize: false,
                single_use: true,
                selective: false,
                persistent: false,
                force_reply: false,
                rows: vec![enums::KeyboardButtonRow::KeyboardButtonRow(Box::new(
                    types::KeyboardButtonRow { buttons: vec![b] },
                ))],
                placeholder: Some("Pick".into()),
            }));
        let msg = message(Some(markup));
        let kb = keyboard_of(&msg).unwrap();
        assert_eq!(
            tg_core::json::dumps_value(&Value::Object(kb.metadata())),
            r#"{"keyboard": "reply", "placeholder": "Pick", "single_use": true}"#
        );
        assert_eq!(
            tg_core::json::dumps_value(&Value::Object(kb.buttons[0].record())),
            r#"{"index": 0, "row": 0, "col": 0, "text": "Hi", "kind": "text", "has_callback": false, "style": "danger", "icon_emoji_id": "5"}"#
        );
        assert!(
            unpressable_reason(&kb.buttons[0])
                .unwrap()
                .starts_with("Error: Selected button is on a reply keyboard")
        );
    }

    #[test]
    fn int_args() {
        assert!(matches!(
            int_or_error(&json!("12"), "message_id"),
            Ok(IntArg::Int(12))
        ));
        assert_eq!(
            int_or_error(&json!("-1"), "message_id").err().unwrap(),
            "Error: message_id must be an integer."
        );
        assert!(matches!(int_or_error(&Value::Null, "x"), Ok(IntArg::None)));
    }

    #[test]
    fn answers() {
        let a = types::messages::BotCallbackAnswer {
            alert: true,
            has_url: false,
            native_ui: false,
            message: Some("Done".into()),
            url: None,
            cache_time: 0,
        };
        assert_eq!(
            answer_result(&a),
            r#"{"response": "Done Telegram displayed an alert to the user.", "alert": true}"#
        );
    }
}
