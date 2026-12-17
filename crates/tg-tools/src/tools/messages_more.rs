//! Message tools from `mark_as_read` on: read state, drafts, calls, search, export and more.

use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasher as _, Hasher as _};

use serde_json::{Map, Value, json};
use tg_client::{Entity, PeerRef, ResolveError};
use tg_core::errors::{ACCESS_DENIED_DEFAULT, CodePrefix, Failure, format_error, privacy_refusal};
use tg_core::files;
use tg_core::format::{LinkEntity, LinkKind, link_metadata_dict};
use tg_core::json as jsonfmt;
use tg_core::peer_text::inner_text;
use tg_core::policy::{ChatIdent, PolicyAction, topic_allowed, topic_limited_tool_message};
use tg_core::sanitize::{MESSAGE_BODY_MAX_LENGTH, sanitize_name, sanitize_user_content};
use tg_core::strconv;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, validate_target,
    with_account,
};
use crate::runtime::Account;
use crate::tools::messages::common::opt_peer_arg;
use crate::tools::messages::{filters, read, render, send};

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("mark_as_read", mark_as_read)?;
    reg.register("send_reaction", send_reaction)?;
    reg.register("remove_reaction", remove_reaction)?;
    reg.register("get_message_reactions", get_message_reactions)?;
    reg.register("clear_draft", clear_draft)?;
    reg.register("vote_poll", vote_poll)?;
    reg.register("create_poll", create_poll)?;
    reg.register("save_draft", save_draft)?;
    reg.register("get_drafts", get_drafts)?;
    reg.register("list_calls", list_calls)?;
    reg.register("mark_messages_read", mark_messages_read)?;
    reg.register("get_pinned_messages", get_pinned_messages)?;
    reg.register("reply_to_message", reply_to_message_tool)?;
    reg.register("search_messages", search_messages)?;
    reg.register("get_history", get_history)?;
    reg.register("search_global", search_global)?;
    reg.register("search_public_posts", search_public_posts)?;
    reg.register("export_unread_messages", export_unread_messages)?;
    reg.register("export_chat_history", export_chat_history)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// The generic error reply for a failure that is not a Telegram error.
fn other_error(tool: &str) -> String {
    format_error(tool, &Failure::Other, CodePrefix::Auto, None, |_, _| {
        String::new()
    })
    .text
}

/// A non-negative random 63-bit number.
fn random_i64() -> i64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(d.as_nanos());
    }
    let v = h.finish() & 0x7fff_ffff_ffff_ffff;
    i64::try_from(v).unwrap_or(0)
}

/// The raw value of an argument (`null` when missing).
fn raw_arg(args: &Args, name: &str) -> Value {
    args.raw(name).cloned().unwrap_or(Value::Null)
}

/// An integer argument (`None` when null or not an integer).
fn int_arg(args: &Args, name: &str) -> Option<i64> {
    args.raw(name).and_then(Value::as_i64)
}

/// A message id for a TL `int` field; `None` when it does not fit in 32 bits.
fn msg_id(value: i64) -> Option<i32> {
    i32::try_from(value).ok()
}

/// The exact peer of a resolved entity.
fn peer_of(e: &Entity) -> Option<PeerRef<'static>> {
    e.peer().map(|(k, id)| PeerRef::Peer(k, id))
}

/// Whether a resolved entity is a forum supergroup.
fn is_forum(e: &Entity) -> bool {
    matches!(e, Entity::Chat(enums::Chat::Channel(c)) if c.forum)
}

/// A validated chat argument resolved and checked against the chat policy.
struct Resolved {
    entity: Entity,
}

/// Resolves a validated target and applies the chat policy. `Err` is the reply text.
async fn resolve_checked(
    app: &App,
    acc: &Account,
    tool: &str,
    target: &Target,
    write: bool,
) -> Result<Resolved, String> {
    let policy = &app.policy;
    let checked = policy.has_chat_policy();
    // Under an allowlist, marked variants of a bare id are not guessed.
    let lookup = match target {
        Target::Id(id) if checked && policy.allowlist_enabled() => Target::Alias {
            id: *id,
            wording: id.to_string(),
        },
        other => other.clone(),
    };
    let entity = match resolve_entity(acc, &lookup).await {
        Ok(e) => e,
        Err(e) => return Err(error_reply(tool, &e)),
    };
    if !checked {
        return Ok(Resolved { entity });
    }
    let core = core_entity(&entity);
    let resolved_id = entity.marked_id().unwrap_or(0);
    if policy.is_blocked(Some(ChatIdent::Int(resolved_id)), Some(&core))
        || policy.is_blocked(Some(target.ident()), None)
    {
        return Err(privacy_refusal(tool, Some(ACCESS_DENIED_DEFAULT)));
    }
    if policy.allowlist_enabled() {
        if let Target::Id(id) | Target::Alias { id, .. } = target
            && *id != resolved_id
        {
            return Err(privacy_refusal(
                tool,
                Some("Resolved Telegram peer does not match the allowed ID."),
            ));
        }
        let action = if write {
            PolicyAction::Write
        } else {
            PolicyAction::Read
        };
        if !policy.is_allowed(Some(ChatIdent::Int(resolved_id)), Some(&core), action) {
            return Err(privacy_refusal(
                tool,
                Some("Access to the resolved chat is restricted by TELEGRAM_ALLOWED_CHAT_IDS."),
            ));
        }
    }
    Ok(Resolved { entity })
}

/// Validates and resolves the chat of a tool; `Err` is the final reply.
async fn open_chat(
    app: &App,
    acc: &Account,
    tool: &str,
    chat: &Value,
    write: bool,
) -> Result<(Target, Resolved), String> {
    let action = if write {
        PolicyAction::Write
    } else {
        PolicyAction::Read
    };
    let target = validate_chat(app, acc, tool, chat, action).await?;
    let resolved = resolve_checked(app, acc, tool, &target, write).await?;
    Ok((target, resolved))
}

/// The input peer of a resolved entity, as `resolve_input_entity` returns it.
fn input_of(tool: &str, e: &Entity) -> Result<enums::InputPeer, String> {
    e.input_peer().ok_or_else(|| other_error(tool))
}

/// The `(offset, length)` span of an entity, in UTF-16 units.
fn entity_span(e: &enums::MessageEntity) -> (i32, i32) {
    use enums::MessageEntity as M;
    match e {
        M::Unknown(x) => (x.offset, x.length),
        M::Mention(x) => (x.offset, x.length),
        M::Hashtag(x) => (x.offset, x.length),
        M::BotCommand(x) => (x.offset, x.length),
        M::Url(x) => (x.offset, x.length),
        M::Email(x) => (x.offset, x.length),
        M::Bold(x) => (x.offset, x.length),
        M::Italic(x) => (x.offset, x.length),
        M::Code(x) => (x.offset, x.length),
        M::Pre(x) => (x.offset, x.length),
        M::TextUrl(x) => (x.offset, x.length),
        M::MentionName(x) => (x.offset, x.length),
        M::InputMessageEntityMentionName(x) => (x.offset, x.length),
        M::Phone(x) => (x.offset, x.length),
        M::Cashtag(x) => (x.offset, x.length),
        M::Underline(x) => (x.offset, x.length),
        M::Strike(x) => (x.offset, x.length),
        M::BankCard(x) => (x.offset, x.length),
        M::Spoiler(x) => (x.offset, x.length),
        M::CustomEmoji(x) => (x.offset, x.length),
        M::Blockquote(x) => (x.offset, x.length),
        M::FormattedDate(x) => (x.offset, x.length),
        M::DiffInsert(x) => (x.offset, x.length),
        M::DiffReplace(x) => (x.offset, x.length),
        M::DiffDelete(x) => (x.offset, x.length),
        M::TonAddress(x) => (x.offset, x.length),
        _ => (0, 0),
    }
}

/// The `links` metadata (sanitized entity URLs) of a text and its entities.
fn link_meta(text: &str, entities: &[enums::MessageEntity]) -> Map<String, Value> {
    let links: Vec<LinkEntity<'_>> = entities
        .iter()
        .filter_map(|e| {
            let kind = match e {
                enums::MessageEntity::TextUrl(x) => LinkKind::TextUrl(&x.url),
                enums::MessageEntity::Url(_) => LinkKind::Url,
                enums::MessageEntity::MentionName(x) => LinkKind::MentionName(Some(x.user_id)),
                enums::MessageEntity::InputMessageEntityMentionName(x) => {
                    LinkKind::MentionName(match &x.user_id {
                        enums::InputUser::InputUser(u) => Some(u.user_id),
                        enums::InputUser::FromMessage(u) => Some(u.user_id),
                        _ => None,
                    })
                }
                _ => return None,
            };
            let (offset, length) = entity_span(e);
            Some(LinkEntity {
                offset: offset.into(),
                length: length.into(),
                kind,
            })
        })
        .collect();
    link_metadata_dict(Some(text), &links)
}

/// The `custom_emojis` metadata of a text and its entities (no rich blocks).
fn custom_emoji_meta(text: &str, entities: &[enums::MessageEntity]) -> Map<String, Value> {
    let mut out = Map::new();
    if text.is_empty() {
        return out;
    }
    let mut seen: Vec<String> = Vec::new();
    let mut emojis: Vec<Value> = Vec::new();
    for e in entities {
        let enums::MessageEntity::CustomEmoji(c) = e else {
            continue;
        };
        let id = c.document_id.to_string();
        if seen.contains(&id) {
            continue;
        }
        let inner = inner_text(text, c.offset.into(), c.length.into());
        emojis.push(json!({
            "emoji": sanitize_user_content(Some(&inner), 64, true),
            "id": id,
        }));
        seen.push(id);
    }
    if !emojis.is_empty() {
        out.insert("custom_emojis".into(), Value::Array(emojis));
    }
    out
}

/// The id of the first message a send returned in its updates, if any.
fn first_sent_message_id(result: &enums::Updates) -> Option<i32> {
    let updates = match result {
        enums::Updates::UpdateShortSentMessage(s) => return Some(s.id),
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        _ => return None,
    };
    for update in updates {
        let msg = match update {
            enums::Update::MessageID(u) => return Some(u.id),
            enums::Update::NewMessage(u) => &u.message,
            enums::Update::NewChannelMessage(u) => &u.message,
            enums::Update::EditMessage(u) => &u.message,
            enums::Update::EditChannelMessage(u) => &u.message,
            enums::Update::NewScheduledMessage(u) => &u.message,
            _ => continue,
        };
        let id = match msg {
            enums::Message::Message(m) => m.id,
            enums::Message::Service(m) => m.id,
            enums::Message::Empty(m) => m.id,
            _ => continue,
        };
        return Some(id);
    }
    None
}

/// Appends a `MessageIDs: [id]` line (`[null]` when unknown) to a reply text.
fn append_first_sent_message_id(text: &str, result: &enums::Updates) -> String {
    let id = first_sent_message_id(result).map_or(Value::Null, Value::from);
    format!(
        "{text}\nMessageIDs: {}",
        jsonfmt::dumps_value(&Value::Array(vec![id]))
    )
}

/// A JSON string as is; any other value in its repr form.
fn plain_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => tg_mcp::reprfmt::repr(other),
    }
}

/// Validates `chat_id` for a tool that is not topic aware: the id checks, the chat policy,
/// and the refusal for a chat limited to forum topics.
async fn validate_chat(
    app: &App,
    acc: &Account,
    tool: &str,
    chat: &Value,
    action: PolicyAction,
) -> Result<Target, String> {
    validate_target(app, Some(acc), tool, "chat_id", chat, action).await
}

/// The General topic of a forum.
const GENERAL_TOPIC_ID: i32 = 1;

/// `{"topics": ...}` metadata, or `None` when there are no topics.
fn topics_metadata(topics: Map<String, Value>) -> Option<Map<String, Value>> {
    if topics.is_empty() {
        return None;
    }
    let mut meta = Map::new();
    meta.insert("topics".into(), Value::Object(topics));
    Some(meta)
}

// ---------------------------------------------------------------------------------------------
// mark_as_read
// ---------------------------------------------------------------------------------------------

async fn mark_as_read(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "mark_as_read";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let chat = &chat;
        async move {
            let (target, r) = match open_chat(app, &acc, TOOL, chat, true).await {
                Ok(v) => v,
                Err(text) => return Ok(text),
            };
            let text = async {
                let chat_id = r.entity.marked_id().unwrap_or(0);
                if let Some(err) = app.policy.read_status_error(chat_id) {
                    return privacy_refusal(TOOL, Some(err));
                }
                let Some(peer) = peer_of(&r.entity) else {
                    return other_error(TOOL);
                };
                match acc.client.send_read_acknowledge(peer, 0).await {
                    Ok(_) => format!("Marked all messages as read in chat {target}."),
                    Err(e) => error_reply(TOOL, &e),
                }
            }
            .await;
            Ok(text)
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// Reactions
// ---------------------------------------------------------------------------------------------

async fn send_reaction(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_reaction";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let message_id = int_arg(&args, "message_id").unwrap_or(0);
    let emoji: String = args.get("emoji")?;
    let big = args.raw("big").and_then(Value::as_bool).unwrap_or(false);
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let (chat, emoji) = (&chat, &emoji);
        async move {
            let target = match validate_chat(app, &acc, TOOL, chat, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let reaction = if let Some(document_id) = emoji.strip_prefix("custom:") {
                let id = (document_id.is_ascii() && strconv::is_digit_str(document_id))
                    .then(|| document_id.parse::<i64>().ok())
                    .flatten()
                    .filter(|&id| id > 0);
                let Some(document_id) = id else {
                    return Ok(
                        "Error: Invalid custom reaction. Use custom:<positive document ID>."
                            .to_owned(),
                    );
                };
                enums::Reaction::CustomEmoji(Box::new(types::ReactionCustomEmoji { document_id }))
            } else {
                enums::Reaction::Emoji(Box::new(types::ReactionEmoji {
                    emoticon: emoji.clone(),
                }))
            };
            let r = match resolve_checked(app, &acc, TOOL, &target, true).await {
                Ok(r) => r,
                Err(text) => return Ok(text),
            };
            let text = async {
                let peer = match input_of(TOOL, &r.entity) {
                    Ok(p) => p,
                    Err(t) => return t,
                };
                let Some(msg_id) = msg_id(message_id) else {
                    return other_error(TOOL);
                };
                let req = functions::messages::SendReaction {
                    big,
                    add_to_recent: false,
                    peer,
                    msg_id,
                    reaction: Some(vec![reaction]),
                };
                match acc.client.invoke(&req).await {
                    Ok(u) => {
                        acc.client.feed_own_updates(&u);
                        format!("Reaction '{emoji}' sent to message {message_id} in chat {target}.")
                    }
                    Err(e) => error_reply(TOOL, &ResolveError::Rpc(e)),
                }
            }
            .await;
            Ok(text)
        }
    }))
    .await
}

async fn remove_reaction(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "remove_reaction";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let message_id = int_arg(&args, "message_id").unwrap_or(0);
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let chat = &chat;
        async move {
            let (target, r) = match open_chat(app, &acc, TOOL, chat, true).await {
                Ok(v) => v,
                Err(text) => return Ok(text),
            };
            let text = async {
                let peer = match input_of(TOOL, &r.entity) {
                    Ok(p) => p,
                    Err(t) => return t,
                };
                let Some(msg_id) = msg_id(message_id) else {
                    return other_error(TOOL);
                };
                let req = functions::messages::SendReaction {
                    big: false,
                    add_to_recent: false,
                    peer,
                    msg_id,
                    reaction: Some(Vec::new()),
                };
                match acc.client.invoke(&req).await {
                    Ok(u) => {
                        acc.client.feed_own_updates(&u);
                        format!("Reaction removed from message {message_id} in chat {target}.")
                    }
                    Err(e) => error_reply(TOOL, &ResolveError::Rpc(e)),
                }
            }
            .await;
            Ok(text)
        }
    }))
    .await
}

async fn get_message_reactions(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_message_reactions";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let message_id = int_arg(&args, "message_id").unwrap_or(0);
    let limit = int_arg(&args, "limit").unwrap_or(50);
    let reaction = match reaction_filter(args.raw("reaction")) {
        Ok(r) => r,
        Err(m) => return Ok(tg_core::errors::validation_refusal(TOOL, &m)),
    };
    let offset = args
        .raw("offset")
        .and_then(Value::as_str)
        .filter(|o| !o.is_empty())
        .map(str::to_owned);
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let chat = &chat;
        let (reaction, offset) = (&reaction, &offset);
        async move {
            let (target, r) = match open_chat(app, &acc, TOOL, chat, false).await {
                Ok(v) => v,
                Err(text) => return Ok(text),
            };
            let (Some(id), Some(limit)) = (msg_id(message_id), msg_id(limit)) else {
                return Ok(other_error(TOOL));
            };
            let Some(peer_ref) = peer_of(&r.entity) else {
                return Ok(other_error(TOOL));
            };
            let message = match acc.client.get_messages_by_id(Some(peer_ref), &[id]).await {
                Ok(m) => m.into_iter().next().flatten(),
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            let Some(message) = message else {
                return Ok(format!(
                    "Error: Message {message_id} not found in chat {target}."
                ));
            };
            let has_results = message
                .as_message()
                .and_then(|m| m.reactions.as_ref())
                .is_some_and(|r| match r {
                    enums::MessageReactions::MessageReactions(r) => !r.results.is_empty(),
                    _ => false,
                });
            let chat_str = target.to_string();
            if !has_results {
                let payload = json!({
                    "message_id": message_id,
                    "chat_id": chat_str,
                    "reactions": [],
                    "count": 0,
                });
                return Ok(jsonfmt::dumps_indent2(&payload).unwrap_or_default());
            }
            let peer = match input_of(TOOL, &r.entity) {
                Ok(p) => p,
                Err(t) => return Ok(t),
            };
            let req = functions::messages::GetMessageReactionsList {
                peer,
                id,
                reaction: reaction.clone(),
                offset: offset.clone(),
                limit,
            };
            let list = match acc.client.invoke(&req).await {
                Ok(enums::messages::MessageReactionsList::MessageReactionsList(l)) => l,
                Ok(_) => return Ok(other_error(TOOL)),
                Err(e) => return Ok(error_reply(TOOL, &ResolveError::Rpc(e))),
            };
            let mut data = Vec::with_capacity(list.reactions.len());
            for reaction in &list.reactions {
                let enums::MessagePeerReaction::MessagePeerReaction(reaction) = reaction else {
                    continue;
                };
                let user_id = match &reaction.peer_id {
                    enums::Peer::User(u) => Value::from(u.user_id),
                    _ => Value::Null,
                };
                let emoji = match &reaction.reaction {
                    enums::Reaction::Emoji(e) => {
                        Value::from(sanitize_user_content(Some(&e.emoticon), 64, true))
                    }
                    enums::Reaction::CustomEmoji(c) => {
                        Value::from(format!("custom:{}", c.document_id))
                    }
                    _ => Value::Null,
                };
                data.push(json!({
                    "user_id": user_id,
                    "emoji": emoji,
                    "date": isoformat_utc(reaction.date.into()),
                }));
            }
            let count = data.len();
            let mut payload = json!({
                "message_id": message_id,
                "chat_id": chat_str,
                "reactions": data,
                "count": count,
            });
            // The cursor for the next page, when Telegram has more.
            if let (Some(next), Value::Object(map)) = (list.next_offset.as_ref(), &mut payload) {
                map.insert("next_offset".into(), Value::from(next.as_str()));
            }
            Ok(jsonfmt::dumps_indent2(&payload).unwrap_or_default())
        }
    }))
    .await
}

/// The `reaction` filter of `get_message_reactions`: an emoji, or `custom:<document id>` for a
/// custom emoji (the form the results use). Null or empty lists every reaction.
fn reaction_filter(value: Option<&Value>) -> Result<Option<enums::Reaction>, String> {
    let text = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => s.trim(),
        Some(_) => return Err("Error: reaction must be an emoji string.".to_owned()),
    };
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(id) = text.strip_prefix("custom:") {
        let Ok(document_id) = id.trim().parse::<i64>() else {
            return Err(format!(
                "Error: Invalid custom emoji reaction '{text}'. Use custom:<document id>."
            ));
        };
        return Ok(Some(enums::Reaction::CustomEmoji(Box::new(
            types::ReactionCustomEmoji { document_id },
        ))));
    }
    Ok(Some(enums::Reaction::Emoji(Box::new(
        types::ReactionEmoji {
            emoticon: text.to_owned(),
        },
    ))))
}

#[cfg(test)]
mod reaction_filter_tests {
    use super::*;

    #[test]
    fn reaction_filters() {
        assert_eq!(reaction_filter(None), Ok(None));
        assert_eq!(reaction_filter(Some(&json!(null))), Ok(None));
        assert_eq!(reaction_filter(Some(&json!(" "))), Ok(None));
        assert_eq!(
            reaction_filter(Some(&json!("\u{1f44d}"))),
            Ok(Some(enums::Reaction::Emoji(Box::new(
                types::ReactionEmoji {
                    emoticon: "\u{1f44d}".into()
                }
            ))))
        );
        assert_eq!(
            reaction_filter(Some(&json!("custom:5368324170671202286"))),
            Ok(Some(enums::Reaction::CustomEmoji(Box::new(
                types::ReactionCustomEmoji {
                    document_id: 5_368_324_170_671_202_286
                }
            ))))
        );
        assert!(reaction_filter(Some(&json!("custom:abc"))).is_err());
        assert!(reaction_filter(Some(&json!(5))).is_err());
    }
}

// ---------------------------------------------------------------------------------------------
// clear_draft
// ---------------------------------------------------------------------------------------------

async fn clear_draft(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "clear_draft";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let chat = &chat;
        async move {
            let (target, r) = match open_chat(app, &acc, TOOL, chat, true).await {
                Ok(v) => v,
                Err(text) => return Ok(text),
            };
            let text = async {
                let peer = match input_of(TOOL, &r.entity) {
                    Ok(p) => p,
                    Err(t) => return t,
                };
                let req = save_draft_request(peer, String::new(), false, None, None);
                match acc.client.invoke(&req).await {
                    Ok(_) => format!("Draft cleared from chat {target}."),
                    Err(e) => error_reply(TOOL, &ResolveError::Rpc(e)),
                }
            }
            .await;
            Ok(text)
        }
    }))
    .await
}

fn save_draft_request(
    peer: enums::InputPeer,
    message: String,
    no_webpage: bool,
    reply_to: Option<enums::InputReplyTo>,
    entities: Option<Vec<enums::MessageEntity>>,
) -> functions::messages::SaveDraft {
    functions::messages::SaveDraft {
        no_webpage,
        invert_media: false,
        reply_to,
        peer,
        message,
        entities,
        media: None,
        effect: None,
        suggested_post: None,
        rich_message: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Polls
// ---------------------------------------------------------------------------------------------

async fn vote_poll(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "vote_poll";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let message_id = args.raw("message_id").cloned().unwrap_or(Value::Null);
    let indices = args.raw("option_indices").cloned().unwrap_or(Value::Null);
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let (chat, message_id, indices) = (&chat, &message_id, &indices);
        async move {
            let target = match validate_chat(app, &acc, TOOL, chat, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let text = vote_poll_body(app, &acc, &target, message_id, indices).await;
            Ok(text.unwrap_or_else(|e| e))
        }
    }))
    .await
}

async fn vote_poll_body(
    app: &App,
    acc: &Account,
    target: &Target,
    message_id: &Value,
    indices: &Value,
) -> Result<String, String> {
    const TOOL: &str = "vote_poll";
    let message_id = message_id
        .as_i64()
        .filter(|&m| m > 0)
        .ok_or_else(|| "Error: message_id must be a positive integer.".to_owned())?;
    let indices: Vec<i64> = indices
        .as_array()
        .filter(|a| !a.is_empty())
        .and_then(|a| a.iter().map(Value::as_i64).collect::<Option<Vec<_>>>())
        .ok_or_else(|| "Error: option_indices must be a non-empty list of integers.".to_owned())?;
    let mut unique = indices.clone();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() != indices.len() {
        return Err("Error: option_indices must not contain duplicates.".to_owned());
    }
    let r = resolve_checked(app, acc, TOOL, target, true).await?;
    let done = |text: String| Ok(text);
    if app.policy.allowlist_enabled()
        && !app.policy.is_allowed(
            Some(target.ident()),
            Some(&core_entity(&r.entity)),
            PolicyAction::Write,
        )
    {
        return done(ACCESS_DENIED_DEFAULT.to_owned());
    }
    let Some(id) = msg_id(message_id) else {
        return done(other_error(TOOL));
    };
    let Some(peer_ref) = peer_of(&r.entity) else {
        return done(other_error(TOOL));
    };
    let message = match acc.client.get_messages_by_id(Some(peer_ref), &[id]).await {
        Ok(m) => m.into_iter().next().flatten(),
        Err(e) => return done(error_reply(TOOL, &e)),
    };
    let poll = message
        .as_ref()
        .and_then(|m| m.as_message())
        .and_then(|m| match &m.media {
            Some(enums::MessageMedia::Poll(p)) => Some(&p.poll),
            _ => None,
        });
    let Some(enums::Poll::Poll(poll)) = poll else {
        return done("Error: Message not found or does not contain a poll.".to_owned());
    };
    if poll.closed {
        return done("Error: Poll is closed.".to_owned());
    }
    if indices.len() > 1 && !poll.multiple_choice {
        return done("Error: This poll only allows one answer.".to_owned());
    }
    let mut options = Vec::with_capacity(indices.len());
    for &i in &indices {
        let answer = usize::try_from(i).ok().and_then(|i| poll.answers.get(i));
        let option = match answer {
            Some(enums::PollAnswer::PollAnswer(a)) => a.option.clone(),
            Some(_) => return done(other_error(TOOL)),
            None => {
                return done(
                    "Error: Answer index out of range (indices are zero-based).".to_owned(),
                );
            }
        };
        options.push(option);
    }
    let Some(peer) = r.entity.input_peer() else {
        return done(other_error(TOOL));
    };
    let req = functions::messages::SendVote {
        peer,
        msg_id: id,
        options,
    };
    match acc.client.invoke(&req).await {
        Ok(u) => {
            acc.client.feed_own_updates(&u);
            done(format!(
                "Vote submitted for poll {message_id} in chat {target}."
            ))
        }
        Err(e) => done(error_reply(TOOL, &ResolveError::Rpc(e))),
    }
}

/// Normalized poll options, or the error reply.
fn poll_options(options: &Value) -> Result<Vec<String>, &'static str> {
    let mut options = options.clone();
    if let Value::String(s) = &options {
        let stripped = strconv::strip(s).to_owned();
        if stripped.starts_with('[')
            && stripped.ends_with(']')
            && let Ok(parsed @ Value::Array(_)) = serde_json::from_str::<Value>(&stripped)
        {
            options = parsed;
        }
        if options.is_string() {
            let parts: Vec<Value> = if stripped.contains('\n') {
                stripped
                    .split('\n')
                    .map(strconv::strip)
                    .filter(|p| !p.is_empty())
                    .map(|p| Value::String(p.to_owned()))
                    .collect()
            } else {
                stripped
                    .split(',')
                    .map(strconv::strip)
                    .filter(|p| !p.is_empty())
                    .map(|p| Value::String(p.to_owned()))
                    .collect()
            };
            options = Value::Array(parts);
        }
    }
    let Value::Array(items) = options else {
        return Err("Error: Poll options must be a list of strings.");
    };
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for opt in &items {
        let text = if let Value::Object(map) = opt {
            let mut val = None;
            for key in ["option", "text", "value", "title", "label"] {
                if let Some(v) = map.get(key).filter(|v| !v.is_null()) {
                    val = Some(strconv::strip(&plain_str(v)).to_owned());
                    break;
                }
            }
            if val.is_none() {
                for v in map.values() {
                    if v.is_null() {
                        continue;
                    }
                    let s = plain_str(v);
                    let s = strconv::strip(&s);
                    if !s.is_empty() {
                        val = Some(s.to_owned());
                        break;
                    }
                }
            }
            val.unwrap_or_default()
        } else {
            strconv::strip(&plain_str(opt)).to_owned()
        };
        if text.is_empty() {
            return Err("Error: Poll options cannot be empty.");
        }
        if text.chars().count() > 100 {
            return Err("Error: Each poll option cannot exceed 100 characters.");
        }
        out.push(text);
    }
    if out.len() < 2 {
        return Err("Error: Poll must have at least 2 options.");
    }
    if out.len() > 10 {
        return Err("Error: Poll can have at most 10 options.");
    }
    let mut unique = out.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != out.len() {
        return Err("Error: Poll options must be unique.");
    }
    Ok(out)
}

/// A TL date bound: seconds since the epoch (naive = UTC), held to the 32-bit range (a later
/// bound means no bound).
fn tl_date(ts: i64) -> i32 {
    i32::try_from(ts).unwrap_or(if ts < 0 { i32::MIN } else { i32::MAX })
}

/// The correct answer of a quiz and its optional explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct QuizAnswer {
    correct: i32,
    explanation: Option<String>,
}

/// Telegram's limit on a quiz explanation, in characters.
const QUIZ_EXPLANATION_MAX: usize = 200;

/// Validates the quiz arguments: `Ok(None)` for a regular poll, `Err` is the reply.
fn quiz_answer(
    quiz: bool,
    correct_option: Option<i64>,
    explanation: Option<&str>,
    option_count: usize,
) -> Result<Option<QuizAnswer>, String> {
    let explanation = explanation
        .map(strconv::strip)
        .filter(|e| !e.is_empty())
        .map(str::to_owned);
    if !quiz {
        if correct_option.is_some() || explanation.is_some() {
            return Err(
                "Error: correct_option and explanation are only for quizzes; set quiz_mode=true."
                    .to_owned(),
            );
        }
        return Ok(None);
    }
    let Some(correct) = correct_option else {
        return Err(
            "Error: A quiz needs correct_option, the zero-based index of the right answer."
                .to_owned(),
        );
    };
    let count = i64::try_from(option_count).unwrap_or(i64::MAX);
    let Some(correct) = (0..count)
        .contains(&correct)
        .then(|| i32::try_from(correct).ok())
        .flatten()
    else {
        return Err(format!(
            "Error: correct_option must be between 0 and {} (indices are zero-based).",
            count - 1
        ));
    };
    if explanation
        .as_ref()
        .is_some_and(|e| e.chars().count() > QUIZ_EXPLANATION_MAX)
    {
        return Err(format!(
            "Error: explanation cannot exceed {QUIZ_EXPLANATION_MAX} characters."
        ));
    }
    Ok(Some(QuizAnswer {
        correct,
        explanation,
    }))
}

/// The answers of a new poll. They are sent as `inputPollAnswer`: Telegram numbers them itself,
/// and a quiz's correct answer is an index into this list (answers that carry their own option
/// bytes make Telegram refuse the quiz with `QUIZ_CORRECT_ANSWER_INVALID`).
fn poll_answers(options: &[String]) -> Vec<enums::PollAnswer> {
    options
        .iter()
        .map(|text| {
            enums::PollAnswer::InputPollAnswer(Box::new(types::InputPollAnswer {
                text: enums::TextWithEntities::TextWithEntities(Box::new(
                    types::TextWithEntities {
                        text: text.clone(),
                        entities: Vec::new(),
                    },
                )),
                media: None,
            }))
        })
        .collect()
}

/// The `inputMediaPoll` of a poll, with the correct answer and explanation of a quiz.
fn poll_media(poll: enums::Poll, quiz: Option<QuizAnswer>) -> enums::InputMedia {
    let (correct_answers, solution, solution_entities) = match quiz {
        Some(q) => {
            let entities = q.explanation.as_ref().map(|_| Vec::new());
            (Some(vec![q.correct]), q.explanation, entities)
        }
        None => (None, None, None),
    };
    enums::InputMedia::Poll(Box::new(types::InputMediaPoll {
        poll,
        correct_answers,
        attached_media: None,
        solution,
        solution_entities,
        solution_media: None,
    }))
}

async fn create_poll(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "create_poll";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let question = raw_arg(&args, "question");
    let options = raw_arg(&args, "options");
    let multiple_choice = args
        .raw("multiple_choice")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let quiz = args
        .raw("quiz_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let public_votes = args
        .raw("public_votes")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let close_date: Option<String> = args.get("close_date")?;
    let topic_id = int_arg(&args, "topic_id");
    let silent = args.raw("silent").and_then(Value::as_bool).unwrap_or(false);
    let correct_option: Option<i64> = args.get("correct_option")?;
    let explanation: Option<String> = args.get("explanation")?;
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let (chat, question, options, close_date) = (&chat, &question, &options, &close_date);
        let explanation = &explanation;
        async move {
            let target = match validate_chat(app, &acc, TOOL, chat, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let question_text = match question {
                Value::Null => String::new(),
                v => strconv::strip(&plain_str(v)).to_owned(),
            };
            if question_text.is_empty() {
                return Ok("Error: Poll question cannot be empty.".into());
            }
            if question_text.chars().count() > 300 {
                return Ok("Error: Poll question cannot exceed 300 characters.".into());
            }
            let options = match poll_options(options) {
                Ok(o) => o,
                Err(e) => return Ok(e.to_owned()),
            };
            let quiz_answer =
                match quiz_answer(quiz, correct_option, explanation.as_deref(), options.len()) {
                    Ok(q) => q,
                    Err(e) => return Ok(e),
                };
            let mut close = None;
            if let Some(cd) = close_date.as_deref().filter(|s| !s.is_empty()) {
                match tg_core::time::parse_isoformat(&cd.replace('Z', "+00:00")) {
                    Some((dt, _)) => match i32::try_from(dt.msg_timestamp()) {
                        Ok(at) => close = Some(at),
                        Err(_) => return Ok(tg_core::time::too_late("close_date", &dt)),
                    },
                    None => {
                        return Ok(
                            "Invalid close_date format. Use YYYY-MM-DD HH:MM:SS format.".into()
                        );
                    }
                }
            }
            let r = match resolve_checked(app, &acc, TOOL, &target, true).await {
                Ok(r) => r,
                Err(text) => return Ok(text),
            };
            if app.policy.allowlist_enabled()
                && let Some(err) = app.policy.check_access(
                    Some(target.ident()),
                    Some(&core_entity(&r.entity)),
                    PolicyAction::Write,
                )
            {
                return Ok(tg_core::errors::privacy_refusal(TOOL, Some(&err)));
            }
            let answers = poll_answers(&options);
            let poll = enums::Poll::Poll(Box::new(types::Poll {
                id: random_i64(),
                closed: false,
                public_voters: public_votes,
                multiple_choice,
                quiz,
                open_answers: false,
                revoting_disabled: false,
                shuffle_answers: false,
                hide_results_until_close: false,
                creator: false,
                subscribers_only: false,
                question: enums::TextWithEntities::TextWithEntities(Box::new(
                    types::TextWithEntities {
                        text: question_text,
                        entities: Vec::new(),
                    },
                )),
                answers,
                close_period: None,
                close_date: close,
                countries_iso2: None,
                hash: 0,
            }));
            let Some(peer) = r.entity.input_peer() else {
                return Ok(other_error(TOOL));
            };
            let reply_to = match topic_id.filter(|&t| t != 0).map(msg_id) {
                None => None,
                Some(None) => return Ok(other_error(TOOL)),
                Some(Some(t)) => Some(reply_to_message(t, None)),
            };
            let req = functions::messages::SendMedia {
                silent,
                background: false,
                clear_draft: false,
                noforwards: false,
                update_stickersets_order: false,
                invert_media: false,
                allow_paid_floodskip: false,
                peer,
                reply_to,
                media: poll_media(poll, quiz_answer),
                message: String::new(),
                random_id: random_i64(),
                reply_markup: None,
                entities: None,
                schedule_date: None,
                schedule_repeat_period: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                allow_paid_stars: None,
                suggested_post: None,
            };
            let text = match acc.client.invoke(&req).await {
                Ok(u) => {
                    acc.client.feed_own_updates(&u);
                    append_first_sent_message_id(
                        &format!("Poll created successfully in chat {target}."),
                        &u,
                    )
                }
                Err(e) => error_reply(TOOL, &ResolveError::Rpc(e)),
            };
            Ok(text)
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// Drafts
// ---------------------------------------------------------------------------------------------

/// A topic argument (integer, string or null) as an integer: `Some(0)` when it does not parse,
/// `i64::MAX` for a number past `i64`.
fn topic_arg(v: &Value) -> Option<i64> {
    match v {
        Value::Null => None,
        Value::Number(n) => Some(n.as_i64().unwrap_or(if n.is_f64() { 0 } else { i64::MAX })),
        Value::String(s) => Some(match strconv::parse_int(s) {
            Some(i) => i.as_i64().unwrap_or_else(|| {
                if strconv::strip(s).starts_with('-') {
                    0
                } else {
                    i64::MAX
                }
            }),
            None => 0,
        }),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => Some(0),
    }
}

/// The forum topic of the message a draft replies to.
async fn draft_reply_topic(
    acc: &Account,
    entity: &Entity,
    reply_to: i32,
) -> Result<Option<i32>, ResolveError> {
    if !matches!(entity.input_peer(), Some(enums::InputPeer::Channel(_))) {
        return Ok(None);
    }
    let Some(peer) = peer_of(entity) else {
        return Ok(None);
    };
    let msg = acc
        .client
        .get_messages_by_id(Some(peer), &[reply_to])
        .await?
        .into_iter()
        .next()
        .flatten();
    Ok(msg
        .and_then(|m| render::message_topic_id(&m, true))
        .and_then(|t| i32::try_from(t).ok()))
}

async fn save_draft(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "save_draft";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let message: String = args.get("message")?;
    let reply_to_msg_id = int_arg(&args, "reply_to_msg_id").filter(|&r| r != 0);
    let no_webpage = args
        .raw("no_webpage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parse_mode: Option<String> = args.get("parse_mode")?;
    let topic_id = raw_arg(&args, "topic_id");
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let (chat, message, parse_mode, topic_id) = (&chat, &message, &parse_mode, &topic_id);
        async move {
            let target = match validate_chat(app, &acc, TOOL, chat, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let mode = strconv::lower(
                parse_mode
                    .as_deref()
                    .filter(|m| !m.is_empty())
                    .unwrap_or("plain"),
            );
            let (text, entities) = match mode.as_str() {
                "html" => match tg_client::text::html::parse(message) {
                    Ok((t, e)) => (t, Some(e)),
                    Err(_) => return Ok(other_error(TOOL)),
                },
                "md" | "markdown" => {
                    let (t, e) = tg_client::text::markdown::parse(message);
                    (t, Some(e))
                }
                "plain" => (message.clone(), None),
                _ => {
                    let shown = parse_mode.as_deref().unwrap_or("None");
                    return Ok(format!(
                        "Error: parse_mode='{shown}' is not supported for drafts. Use 'html', \
                         'md' or 'plain'."
                    ));
                }
            };
            let mut topic = topic_arg(topic_id);
            if topic.is_some_and(|t| t <= 0) {
                return Ok("Error: topic_id must be a positive integer.".into());
            }
            let r = match resolve_checked(app, &acc, TOOL, &target, true).await {
                Ok(r) => r,
                Err(text) => return Ok(text),
            };
            let reply = match reply_to_msg_id.map(msg_id) {
                None => None,
                Some(Some(id)) => Some(id),
                Some(None) => return Ok(other_error(TOOL)),
            };
            if topic.is_none()
                && let Some(reply) = reply
            {
                topic = match draft_reply_topic(&acc, &r.entity, reply).await {
                    Ok(t) => t.map(i64::from),
                    Err(e) => return Ok(error_reply(TOOL, &e)),
                };
                if topic == Some(i64::from(GENERAL_TOPIC_ID)) {
                    topic = None;
                }
            }
            let top = match topic.map(msg_id) {
                None => None,
                Some(Some(t)) => Some(t),
                Some(None) => return Ok(other_error(TOOL)),
            };
            let reply_to = reply.or(top).map(|id| reply_to_message(id, top));
            let Some(peer) = r.entity.input_peer() else {
                return Ok(other_error(TOOL));
            };
            let entities = entities.filter(|e| !e.is_empty());
            let req = save_draft_request(peer, text, no_webpage, reply_to, entities);
            let reply_text = match acc.client.invoke(&req).await {
                Ok(_) => format!(
                    "Draft saved to chat {target}. Open the chat in Telegram to see and send it."
                ),
                Err(e) => error_reply(TOOL, &ResolveError::Rpc(e)),
            };
            Ok(reply_text)
        }
    }))
    .await
}

/// The JSON record of a draft; `None` for a draft that replies to something other than a
/// message, or of an unknown kind.
fn draft_record(draft: &enums::DraftMessage, peer_id: Option<i64>) -> Option<Value> {
    let mut d = Map::new();
    d.insert("peer_id".into(), json!(peer_id));
    match draft {
        enums::DraftMessage::DraftMessage(m) => {
            let entities = m.entities.as_deref().unwrap_or(&[]);
            d.insert(
                "message".into(),
                json!(sanitize_user_content(
                    Some(&m.message),
                    MESSAGE_BODY_MAX_LENGTH,
                    false
                )),
            );
            d.extend(custom_emoji_meta(&m.message, entities));
            d.extend(link_meta(&m.message, entities));
            d.insert("date".into(), json!(isoformat_utc(m.date.into())));
            d.insert("no_webpage".into(), json!(m.no_webpage));
            let reply = match &m.reply_to {
                None => Value::Null,
                Some(enums::InputReplyTo::Message(r)) => json!(r.reply_to_msg_id),
                Some(_) => return None,
            };
            d.insert("reply_to_msg_id".into(), reply);
            if !entities.is_empty() {
                let html = tg_client::text::html::unparse(&m.message, entities);
                d.insert(
                    "message_html".into(),
                    json!(sanitize_user_content(Some(&html), 16384, false)),
                );
            }
        }
        enums::DraftMessage::Empty(m) => {
            d.insert(
                "message".into(),
                json!(sanitize_user_content(None, MESSAGE_BODY_MAX_LENGTH, false)),
            );
            d.insert(
                "date".into(),
                m.date
                    .filter(|&t| t != 0)
                    .map_or(Value::Null, |t| json!(isoformat_utc(t.into()))),
            );
            d.insert("no_webpage".into(), json!(false));
            d.insert("reply_to_msg_id".into(), Value::Null);
        }
        _ => return None,
    }
    Some(Value::Object(d))
}

async fn get_drafts(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_drafts";
    let app = ctx.state();
    Box::pin(with_account(
        app,
        account_arg(&args),
        true,
        |acc| async move {
            let result = match acc.client.invoke(&functions::messages::GetAllDrafts).await {
                Ok(r) => r,
                Err(e) => return Ok(error_reply(TOOL, &ResolveError::Rpc(e))),
            };
            let (updates, users, chats) = match &result {
                enums::Updates::Updates(u) => (&u.updates[..], &u.users[..], &u.chats[..]),
                enums::Updates::Combined(u) => (&u.updates[..], &u.users[..], &u.chats[..]),
                _ => (&[][..], &[][..], &[][..]),
            };
            let policy = &app.policy;
            let policy_enabled = policy.has_chat_policy();
            let by_id = if policy_enabled {
                tg_client::messages::entity_map(users, chats)
            } else {
                HashMap::new()
            };
            let mut drafts = Vec::new();
            for update in updates {
                let enums::Update::DraftMessage(u) = update else {
                    continue;
                };
                let peer_id = tg_client::messages::marked_peer_id(&u.peer);
                if policy_enabled && let Some(peer_id) = peer_id {
                    let mut chat = by_id.get(&peer_id).map(core_entity);
                    if chat.is_none()
                        && policy.blocklist_has_names()
                        && let Ok(e) = resolve_entity(&acc, &Target::Id(peer_id)).await
                    {
                        chat = Some(core_entity(&e));
                    }
                    let ident = Some(ChatIdent::Int(peer_id));
                    if !policy.is_allowed(ident, chat.as_ref(), PolicyAction::Read) {
                        continue;
                    }
                    let topic = u.top_msg_id.filter(|&t| t != 0).unwrap_or(GENERAL_TOPIC_ID);
                    if let Some(topics) = policy.allowed_topics(ident, chat.as_ref())
                        && !topic_allowed(&topics, topic.into())
                    {
                        continue;
                    }
                }
                match draft_record(&u.draft, peer_id) {
                    Some(d) => drafts.push(d),
                    None => return Ok(other_error(TOOL)),
                }
            }
            if drafts.is_empty() {
                return Ok("No drafts found.".to_owned());
            }
            let count = drafts.len();
            Ok(
                jsonfmt::dumps_indent2(&json!({"drafts": drafts, "count": count}))
                    .unwrap_or_default(),
            )
        },
    ))
    .await
}

// ---------------------------------------------------------------------------------------------
// list_calls
// ---------------------------------------------------------------------------------------------

/// The largest `limit` of `list_calls`.
const CALLS_MAX_LIMIT: i64 = 500;

/// Days from 1970-01-01 to a civil date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A `YYYY-MM-DD` date as the unix time of that UTC midnight.
fn utc_day(value: &str) -> Option<i64> {
    let mut parts = value.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if y.len() != 4 || !digits(y) {
        return None;
    }
    if m.is_empty() || m.len() > 2 || !digits(m) || m == "00" || m == "0" {
        return None;
    }
    // The day may also be space-padded (" 5").
    let d_trim = d.strip_prefix(' ').filter(|r| r.len() == 1).unwrap_or(d);
    if d_trim.is_empty() || d_trim.len() > 2 || !digits(d_trim) {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d_trim.parse().ok()?);
    if !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let max = match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if d > max || y < 1 {
        return None;
    }
    Some(days_from_civil(y, m, d) * 86_400)
}

/// The `peer` of a call record: id, sanitized name, and username and phone when known.
fn call_peer(user_id: i64, users: &HashMap<i64, &types::User>) -> Value {
    let mut peer = Map::new();
    peer.insert("id".into(), json!(user_id));
    let user = users.get(&user_id);
    let name = user.map_or_else(String::new, |u| {
        sanitize_name(&tg_core::format::person_name(
            u.first_name.as_deref(),
            u.last_name.as_deref(),
            u.deleted,
        ))
    });
    peer.insert("name".into(), json!(name));
    if let Some(u) = user {
        if let Some(v) = u.username.as_deref().filter(|v| !v.is_empty()) {
            peer.insert("username".into(), json!(v));
        }
        if let Some(v) = u.phone.as_deref().filter(|v| !v.is_empty()) {
            peer.insert("phone".into(), json!(v));
        }
    }
    Value::Object(peer)
}

/// The record of a phone call service message, or `None` when it is not a call, falls outside
/// the date range or is hidden by the chat policy.
fn visible_call_record(
    app: &App,
    msg: &enums::Message,
    users: &HashMap<i64, &types::User>,
    min_date: Option<i64>,
    max_date: Option<i64>,
    filter_enabled: bool,
) -> Option<Value> {
    let enums::Message::Service(m) = msg else {
        return None;
    };
    let enums::MessageAction::PhoneCall(action) = &m.action else {
        return None;
    };
    let date = i64::from(m.date);
    if max_date.is_some_and(|max| date >= max) || min_date.is_some_and(|min| date < min) {
        return None;
    }
    let user_id = tg_client::messages::marked_peer_id(&m.peer_id)?;
    if filter_enabled {
        let entity = users
            .get(&user_id)
            .map(|u| core_entity(&Entity::User(Box::new((*u).clone()))));
        if !app.policy.is_allowed(
            Some(ChatIdent::Int(user_id)),
            entity.as_ref(),
            PolicyAction::Read,
        ) {
            return None;
        }
    }
    let end_reason = action.reason.as_ref().map(|r| match r {
        enums::PhoneCallDiscardReason::Missed => "missed",
        enums::PhoneCallDiscardReason::Disconnect => "disconnect",
        enums::PhoneCallDiscardReason::Hangup => "hangup",
        enums::PhoneCallDiscardReason::Busy => "busy",
        enums::PhoneCallDiscardReason::MigrateConferenceCall(_) => "migrateconferencecall",
        _ => "unknown",
    });
    Some(json!({
        "id": m.id,
        "peer": call_peer(user_id, users),
        "date": isoformat_utc(date),
        "direction": if m.out { "outgoing" } else { "incoming" },
        "duration": action.duration.unwrap_or(0),
        "end_reason": end_reason,
        "video": action.video,
    }))
}

async fn list_calls(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "list_calls";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let from_date: Option<String> = args.get("from_date")?;
    let to_date: Option<String> = args.get("to_date")?;
    let limit = int_arg(&args, "limit").unwrap_or(50);
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let (chat, from_date, to_date) = (&chat, &from_date, &to_date);
        async move {
            let target = if chat.is_null() {
                None
            } else {
                match validate_chat(app, &acc, TOOL, chat, PolicyAction::Read).await {
                    Ok(t) => Some(t),
                    Err(text) => return Ok(text),
                }
            };
            if !(1..=CALLS_MAX_LIMIT).contains(&limit) {
                return Ok(other_error(TOOL));
            }
            let day = |v: &Option<String>| -> Result<Option<i64>, ()> {
                match v.as_deref().filter(|s| !s.is_empty()) {
                    None => Ok(None),
                    Some(s) => utc_day(s).map(Some).ok_or(()),
                }
            };
            let (Ok(min_date), Ok(max_date)) = (day(from_date), day(to_date)) else {
                return Ok(other_error(TOOL));
            };
            let max_date = max_date.map(|d| d + 86_400);
            if let (Some(min), Some(max)) = (min_date, max_date)
                && min >= max
            {
                return Ok(other_error(TOOL));
            }
            let peer = match &target {
                None => enums::InputPeer::Empty,
                Some(t) => match resolve_checked(app, &acc, TOOL, t, false).await {
                    Ok(r) => match r.entity.input_peer() {
                        Some(p) => p,
                        None => return Ok(other_error(TOOL)),
                    },
                    Err(text) => return Ok(text),
                },
            };
            let filter_enabled = app.policy.has_chat_policy();
            let mut records: Vec<Value> = Vec::new();
            let mut offset_id = 0;
            let wanted_total = usize::try_from(limit).unwrap_or(0);
            while records.len() < wanted_total {
                let wanted = 100.min(wanted_total - records.len());
                let request_offset = offset_id;
                let req = functions::messages::Search {
                    peer: peer.clone(),
                    q: String::new(),
                    from_id: None,
                    saved_peer_id: None,
                    saved_reaction: None,
                    top_msg_id: None,
                    filter: enums::MessagesFilter::InputMessagesFilterPhoneCalls(Box::new(
                        types::InputMessagesFilterPhoneCalls { missed: false },
                    )),
                    min_date: min_date.map_or(0, tl_date),
                    max_date: max_date.map_or(0, tl_date),
                    offset_id,
                    add_offset: 0,
                    limit: i32::try_from(wanted).unwrap_or(100),
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                };
                let response = match acc.client.invoke(&req).await {
                    Ok(r) => r,
                    Err(e) => return Ok(error_reply(TOOL, &ResolveError::Rpc(e))),
                };
                let (whole, messages, users) = match &response {
                    enums::messages::Messages::Messages(r) => (true, &r.messages, &r.users),
                    enums::messages::Messages::Slice(r) => (false, &r.messages, &r.users),
                    enums::messages::Messages::ChannelMessages(r) => (false, &r.messages, &r.users),
                    _ => return Ok(other_error(TOOL)),
                };
                let users: HashMap<i64, &types::User> = users
                    .iter()
                    .filter_map(|u| match u {
                        enums::User::User(u) => Some((u.id, &**u)),
                        _ => None,
                    })
                    .collect();
                for msg in messages {
                    offset_id = match msg {
                        enums::Message::Message(m) => m.id,
                        enums::Message::Service(m) => m.id,
                        enums::Message::Empty(m) => m.id,
                        _ => offset_id,
                    };
                    if let Some(record) =
                        visible_call_record(app, msg, &users, min_date, max_date, filter_enabled)
                    {
                        records.push(record);
                    }
                }
                if whole || messages.len() < wanted || offset_id == request_offset {
                    break;
                }
            }
            if records.is_empty() {
                return Ok("No calls found matching the criteria.".to_owned());
            }
            records.truncate(wanted_total);
            Ok(tg_core::sanitize::format_tool_result(records, None))
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// mark_messages_read
// ---------------------------------------------------------------------------------------------

/// The dialog of one chat, fetched to read its unread counters.
async fn read_dialog(
    acc: &Account,
    peer: &enums::InputPeer,
    chat_id: i64,
) -> Result<types::Dialog, Result<String, ToolError>> {
    let req = functions::messages::GetPeerDialogs {
        peers: vec![enums::InputDialogPeer::InputDialogPeer(Box::new(
            types::InputDialogPeer { peer: peer.clone() },
        ))],
    };
    let res = acc
        .client
        .invoke(&req)
        .await
        .map_err(|e| Ok(error_reply("mark_messages_read", &ResolveError::Rpc(e))))?;
    let enums::messages::PeerDialogs::PeerDialogs(res) = res else {
        return Err(Ok(other_error("mark_messages_read")));
    };
    for d in &res.dialogs {
        if let enums::Dialog::Dialog(d) = d
            && tg_client::messages::marked_peer_id(&d.peer) == Some(chat_id)
        {
            return Ok((**d).clone());
        }
    }
    Err(Err(ToolError::failed(
        "Could not verify the read status of the requested chat.",
    )))
}

/// The reply of `mark_messages_read`: status, ids and unread counts before and after.
fn read_status_result(
    status: &str,
    chat_id: i64,
    ids: &BTreeSet<i64>,
    before: &types::Dialog,
    after: &types::Dialog,
) -> String {
    tg_core::sanitize::format_tool_result(
        vec![json!({
            "status": status,
            "chat_id": chat_id,
            "message_ids": ids.iter().collect::<Vec<_>>(),
            "read_through": after.read_inbox_max_id,
            "unread_before": before.unread_count,
            "unread_after": after.unread_count,
        })],
        None,
    )
}

async fn mark_messages_read(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "mark_messages_read";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let ids = raw_arg(&args, "message_ids");
    let dry_run = args
        .raw("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let (chat, ids) = (&chat, &ids);
        async move {
            let target = validate_chat(app, &acc, TOOL, chat, PolicyAction::Read)
                .await
                .map_err(ToolError::Failed)?;
            mark_messages_read_body(app, &acc, &target, ids, dry_run).await
        }
    }))
    .await
}

async fn mark_messages_read_body(
    app: &App,
    acc: &Account,
    target: &Target,
    ids: &Value,
    dry_run: bool,
) -> Result<String, ToolError> {
    const TOOL: &str = "mark_messages_read";
    const MAX_ID: i64 = 2_147_483_647;
    let fail = |m: &str| Err(ToolError::failed(m));
    let list: Vec<i64> = ids
        .as_array()
        .map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_i64).collect());
    let approved: BTreeSet<i64> = list.iter().copied().collect();
    if approved.is_empty() || approved.len() != list.len() {
        return fail("Provide at least one message ID with no duplicates.");
    }
    if approved.iter().any(|&m| !(0 < m && m <= MAX_ID)) {
        return fail("Message IDs must be positive Telegram message IDs.");
    }
    let boundary = approved.iter().copied().max().unwrap_or(0);
    let chat_id = match target {
        Target::Id(id) | Target::Alias { id, .. } => *id,
        Target::Handle(_) => 0,
    };
    if let Some(err) = app.policy.read_status_error(chat_id) {
        return fail(err);
    }
    let wrap = |detail: String, written: bool| {
        if written {
            ToolError::Failed(format!(
                "Read status could not be confirmed. Check it before retrying. {detail}"
            ))
        } else {
            ToolError::Failed(detail)
        }
    };
    let entity = match resolve_checked(app, acc, TOOL, target, false).await {
        Ok(r) => r.entity,
        Err(text) => return Err(ToolError::Failed(text)),
    };
    if entity.marked_id() != Some(chat_id) {
        return fail("Resolved Telegram chat does not match the requested ID.");
    }
    if let Entity::Chat(enums::Chat::Channel(c)) = &entity
        && (c.forum || c.monoforum)
    {
        return fail("This tool does not change read status in forum chats.");
    }
    let Some(peer) = entity.input_peer() else {
        return Err(wrap(other_error(TOOL), false));
    };
    let unwrap_dialog = |r: Result<String, ToolError>, written: bool| match r {
        Ok(text) => wrap(text, written),
        Err(e) => e,
    };
    let before = read_dialog(acc, &peer, chat_id)
        .await
        .map_err(|r| unwrap_dialog(r, false))?;
    let read_max = i64::from(before.read_inbox_max_id);
    let pending: BTreeSet<i64> = approved.iter().copied().filter(|&m| m > read_max).collect();
    if pending.is_empty() {
        return Ok(read_status_result(
            "already_read",
            chat_id,
            &approved,
            &before,
            &before,
        ));
    }
    if before.unread_mark {
        return fail("The chat was manually marked unread. Its status was preserved.");
    }
    if usize::try_from(before.unread_count).unwrap_or(0) < pending.len() {
        return fail("Some supplied IDs are not unread incoming messages.");
    }
    let upper = if i64::from(before.top_message) < MAX_ID {
        before.top_message + 1
    } else {
        0
    };
    let Some(peer_ref) = peer_of(&entity) else {
        return Err(wrap(other_error(TOOL), false));
    };
    let params = tg_client::IterParams {
        min_id: before.read_inbox_max_id,
        max_id: upper,
        ..tg_client::IterParams::default()
    };
    let mut it = acc
        .client
        .iter_messages(Some(peer_ref), params)
        .await
        .map_err(|e| wrap(error_reply(TOOL, &e), false))?;
    let mut unread_seen: i64 = 0;
    let mut seen = BTreeSet::new();
    loop {
        let message = match it.next().await {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => return Err(wrap(error_reply(TOOL, &e), false)),
        };
        if message.out() {
            continue;
        }
        unread_seen += 1;
        let id = i64::from(message.id());
        if id > boundary {
            continue;
        }
        if !pending.contains(&id) {
            return Err(ToolError::Failed(format!(
                "Unread message {id} would also be marked read. No status changed."
            )));
        }
        seen.insert(id);
    }
    if seen != pending || unread_seen != i64::from(before.unread_count) {
        return fail("Could not match the supplied IDs to the unread history. No status changed.");
    }
    if dry_run {
        return Ok(read_status_result(
            "ready", chat_id, &approved, &before, &before,
        ));
    }
    let current = read_dialog(acc, &peer, chat_id)
        .await
        .map_err(|r| unwrap_dialog(r, false))?;
    if current.unread_mark || current.read_inbox_max_id != before.read_inbox_max_id {
        return fail("The read status changed during verification. Check it before retrying.");
    }
    if let Some(err) = app.policy.read_status_error(chat_id) {
        return fail(err);
    }
    let write_requested = true;
    let max_id = i32::try_from(boundary).unwrap_or(i32::MAX);
    let Some(peer_ref) = peer_of(&entity) else {
        return Err(wrap(other_error(TOOL), write_requested));
    };
    acc.client
        .send_read_acknowledge(peer_ref, max_id)
        .await
        .map_err(|e| wrap(error_reply(TOOL, &e), write_requested))?;
    let after = read_dialog(acc, &peer, chat_id)
        .await
        .map_err(|r| unwrap_dialog(r, write_requested))?;
    if i64::from(after.read_inbox_max_id) < boundary {
        return fail("Telegram did not confirm that the supplied messages are read.");
    }
    Ok(read_status_result(
        "marked_read",
        chat_id,
        &approved,
        &before,
        &after,
    ))
}

// ---------------------------------------------------------------------------------------------
// get_pinned_messages
// ---------------------------------------------------------------------------------------------

/// A short description of a message's sender.
fn sender_info(msg: &tg_client::Message) -> String {
    let sender = msg.sender.as_ref().map(core_entity);
    tg_core::format::sender_info(sender.as_ref(), msg.sender_id())
}

async fn get_pinned_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_pinned_messages";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let chat = &chat;
        async move {
            let (_, r) = match open_chat(app, &acc, TOOL, chat, false).await {
                Ok(v) => v,
                Err(text) => return Ok(text),
            };
            let Some(peer) = peer_of(&r.entity) else {
                return Ok(other_error(TOOL));
            };
            let params = tg_client::IterParams {
                limit: Some(100),
                filter: Some(enums::MessagesFilter::InputMessagesFilterPinned),
                ..tg_client::IterParams::default()
            };
            let messages = match acc.client.iter_messages(Some(peer), params).await {
                Ok(it) => match it.collect().await {
                    Ok(m) => m,
                    Err(e) => return Ok(error_reply(TOOL, &e)),
                },
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            if messages.is_empty() {
                return Ok("No pinned messages found in this chat.".to_owned());
            }
            let forum = is_forum(&r.entity);
            let mut records = Vec::with_capacity(messages.len());
            for msg in &messages {
                let mut rec = Map::new();
                rec.insert("id".into(), json!(msg.id()));
                rec.insert("sender".into(), json!(sender_info(msg)));
                rec.insert("date".into(), json!(isoformat_utc(msg.date().into())));
                let text = msg.as_message().map(|m| m.message.as_str());
                rec.insert(
                    "text".into(),
                    json!(sanitize_user_content(text, MESSAGE_BODY_MAX_LENGTH, false)),
                );
                let emojis = render::custom_emoji_metadata(msg);
                if !emojis.is_empty() {
                    rec.insert("custom_emojis".into(), Value::Array(emojis));
                }
                let links = render::link_metadata(msg);
                if !links.is_empty() {
                    rec.insert("links".into(), Value::Array(links));
                }
                if let Some(topic) = render::message_topic_id(msg, forum).filter(|&t| t != 0) {
                    rec.insert("topic".into(), json!(topic));
                }
                if let Some(reply) = render::message_reply_id(msg) {
                    rec.insert("reply_to".into(), json!(reply));
                }
                if let Some(quote) = render::reply_quote(msg) {
                    rec.insert("reply_quote".into(), Value::Object(quote));
                }
                records.push(Value::Object(rec));
            }
            let topics = render::topics_for_messages(&acc.client, &r.entity, &messages).await;
            Ok(tg_core::sanitize::format_tool_result(
                records,
                topics_metadata(topics),
            ))
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// reply_to_message
// ---------------------------------------------------------------------------------------------

async fn reply_to_message_tool(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "reply_to_message";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let message_id = int_arg(&args, "message_id").unwrap_or(0);
    let text: String = args.get("text")?;
    let parse_mode: Option<String> = args.get("parse_mode")?;
    let format_date: Option<String> = args.get("format_date")?;
    let custom_emojis: Option<Vec<Value>> = args.get("custom_emojis")?;
    let silent = args.raw("silent").and_then(Value::as_bool).unwrap_or(false);
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let (chat, text, parse_mode, format_date, custom_emojis) =
            (&chat, &text, &parse_mode, &format_date, &custom_emojis);
        async move {
            let (target, r) = match open_chat(app, &acc, TOOL, chat, true).await {
                Ok(v) => v,
                Err(text) => return Ok(text),
            };
            let reply = reply_body(
                &acc,
                &r.entity,
                message_id,
                text,
                parse_mode.as_deref(),
                format_date.as_deref(),
                custom_emojis.as_deref(),
                silent,
            )
            .await;
            let reply = match reply {
                Ok(Some(reply)) => reply,
                Ok(None) => format!("Replied to message {message_id} in chat {target}."),
                Err(e) => error_reply(TOOL, &e),
            };
            Ok(reply)
        }
    }))
    .await
}

/// The body of `reply_to_message` after resolution: `Ok(None)` is the success line.
#[allow(clippy::too_many_arguments)]
async fn reply_body(
    acc: &Account,
    entity: &Entity,
    message_id: i64,
    text: &str,
    parse_mode: Option<&str>,
    format_date: Option<&str>,
    custom_emojis: Option<&[Value]>,
    silent: bool,
) -> Result<Option<String>, ResolveError> {
    const TOOL: &str = "reply_to_message";
    let emojis = custom_emojis.filter(|c| !c.is_empty());
    if let Some(conflict) = send::plain_text_conflict(parse_mode, format_date, emojis.is_some()) {
        return Ok(Some(format!("Error: {conflict}")));
    }
    let peer = entity
        .input_peer()
        .ok_or_else(|| ResolveError::NotFound("no input peer".into()))?;
    if let Some(mode) = parse_mode
        .map(strconv::lower)
        .filter(|m| tg_core::format::is_rich_parse_mode(m))
    {
        return send::send_rich(acc, peer, text, &mode, Some(message_id), silent, TOOL)
            .await
            .map(Some);
    }
    let Some(reply_id) = msg_id(message_id) else {
        return Ok(Some(other_error(TOOL)));
    };
    if format_date.is_some_and(|f| !f.is_empty()) || emojis.is_some() {
        let entities = match send::plain_entities(text, format_date, emojis) {
            Ok(e) => e,
            Err(send::PlainError::Reply(r)) => return Ok(Some(format!("Error: {r}"))),
            Err(send::PlainError::Generic) => return Ok(Some(other_error(TOOL))),
        };
        let mut req = send::send_request(peer, text);
        req.reply_to = Some(send::reply_to_message(reply_id));
        req.entities = Some(entities);
        req.silent = silent;
        let result = acc.client.invoke(&req).await?;
        acc.client.feed_own_updates(&result);
        return Ok(None);
    }
    let mode = send::explicit_parse_mode(parse_mode)?;
    let (body, entities) = send::parse_text(acc, text, mode).await?;
    let opts = tg_client::SendOptions {
        entities,
        reply_to: Some(reply_id),
        silent,
        ..tg_client::SendOptions::default()
    };
    let Some(peer) = peer_of(entity) else {
        return Ok(Some(other_error(TOOL)));
    };
    match acc.client.send_message(peer, &body, opts).await {
        Ok(_) => Ok(None),
        // The request went through; an answer without the message still counts as sent.
        Err(ResolveError::NotFound(m)) if m == "The sent message was not found in the answer" => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------
// search_messages / get_history
// ---------------------------------------------------------------------------------------------

/// The JSON records of messages, forward origins included.
async fn records_of(
    acc: &Account,
    messages: &[tg_client::Message],
    chat_id: Option<i64>,
    forum: bool,
) -> Vec<Value> {
    let fwd = render::forward_entities(&acc.client, messages).await;
    messages
        .iter()
        .map(|m| Value::Object(render::message_to_dict_with(m, chat_id, forum, &fwd)))
        .collect()
}

async fn search_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "search_messages";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let query: String = args.get("query")?;
    let limit = int_arg(&args, "limit").unwrap_or(20);
    let topic_id = raw_arg(&args, "topic_id");
    let filter: Option<String> = args.get("filter")?;
    let from_user = raw_arg(&args, "from_user");
    let min_date: Option<String> = args.get("min_date")?;
    let max_date: Option<String> = args.get("max_date")?;
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let (chat, query, topic_id, from_user) = (&chat, &query, &topic_id, &from_user);
        let (filter, min_date, max_date) = (&filter, &min_date, &max_date);
        async move {
            let target =
                match validate_target(app, Some(&acc), TOOL, "chat_id", chat, PolicyAction::Read)
                    .await
                {
                    Ok(t) => t,
                    Err(text) => return Ok(text),
                };
            let filter = match filters::filter_arg(filter.as_deref()) {
                Ok(f) => f,
                Err(reply) => return Ok(reply),
            };
            let (min_date, max_date) =
                match filters::date_range(min_date.as_deref(), max_date.as_deref()) {
                    Ok(r) => r,
                    Err(reply) => return Ok(reply),
                };
            let sender =
                match opt_peer_arg(app, &acc, TOOL, "from_user", from_user, PolicyAction::Read)
                    .await
                {
                    Ok(s) => s,
                    Err(reply) => return Ok(reply),
                };
            let entity = match resolve_checked(app, &acc, TOOL, &target, false).await {
                Ok(r) => r.entity,
                Err(text) => return Ok(text),
            };
            let allowed = read::allowed_topics(app, &target, &entity);
            let effective = match render::effective_read_topics(TOOL, &target, topic_id, allowed) {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let Some(peer) = peer_of(&entity) else {
                return Ok(other_error(TOOL));
            };
            let base = tg_client::IterParams {
                search: Some(query),
                filter,
                from_user: sender.as_ref().and_then(peer_of),
                offset_date: max_date,
                min_date,
                // The topic is searched server-side; General and several allowed topics are
                // still filtered below.
                top_msg_id: render::topic_thread(&entity, &effective),
                ..tg_client::IterParams::default()
            };
            let messages = if effective.is_none() {
                let params = tg_client::IterParams {
                    limit: Some(limit),
                    ..base
                };
                match acc.client.iter_messages(Some(peer), params).await {
                    Ok(it) => it.collect().await,
                    Err(e) => Err(e),
                }
            } else {
                match acc.client.iter_messages(Some(peer), base).await {
                    Ok(mut it) => {
                        let wanted = usize::try_from(limit).unwrap_or(0);
                        render::collect_allowed_topics(&mut it, &effective, wanted).await
                    }
                    Err(e) => Err(e),
                }
            };
            let messages = match messages {
                Ok(m) => m,
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            let numeric = entity.marked_id();
            super::messages::prefetch::prefetch_transcripts(&acc, &entity, numeric, &messages)
                .await;
            let records = records_of(&acc, &messages, numeric, is_forum(&entity)).await;
            let topics = render::topics_for_messages(&acc.client, &entity, &messages).await;
            Ok(tg_core::sanitize::format_tool_result(
                records,
                topics_metadata(topics),
            ))
        }
    }))
    .await
}

/// The chat a history row may be shown under, or `None` when the policy hides it.
fn history_message_source(app: &App, msg: &tg_client::Message, requested: &Entity) -> Option<i64> {
    let requested_id = requested.marked_id().unwrap_or(0);
    let policy = &app.policy;
    let Some(source_id) = msg.chat_id() else {
        return (!policy.has_chat_policy()).then_some(requested_id);
    };
    if source_id == requested_id {
        return Some(source_id);
    }
    let source_chat = msg
        .chat
        .as_ref()
        .filter(|c| c.marked_id() == Some(source_id))
        .map(core_entity);
    // Without the chat object a username rule cannot be checked: hide the row.
    if source_chat.is_none() && policy.blocklist_has_names() {
        return None;
    }
    let ident = Some(ChatIdent::Int(source_id));
    if !policy.is_allowed(ident, source_chat.as_ref(), PolicyAction::Read) {
        return None;
    }
    let topics = policy.allowed_topics(ident, source_chat.as_ref());
    if !render::in_allowed_topics(msg, &topics) {
        return None;
    }
    Some(source_id)
}

async fn get_history(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_history";
    let app = ctx.state();
    let chat = raw_arg(&args, "chat_id");
    let limit = int_arg(&args, "limit").unwrap_or(100);
    let topic_id = raw_arg(&args, "topic_id");
    let offset_date: Option<String> = args.get("offset_date")?;
    let offset_date =
        match filters::opt_date(offset_date.as_deref(), "offset_date", filters::DayEnd::End) {
            Ok(d) => d,
            Err(reply) => return Ok(reply),
        };
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let (chat, topic_id) = (&chat, &topic_id);
        async move {
            let target =
                match validate_target(app, Some(&acc), TOOL, "chat_id", chat, PolicyAction::Read)
                    .await
                {
                    Ok(t) => t,
                    Err(text) => return Ok(text),
                };
            let entity = match resolve_checked(app, &acc, TOOL, &target, false).await {
                Ok(r) => r.entity,
                Err(text) => return Ok(text),
            };
            let allowed = read::allowed_topics(app, &target, &entity);
            let mut topic_id = topic_id.clone();
            if topic_id.is_null()
                && let Some(topics) = &allowed
            {
                if topics.len() > 1 {
                    return Ok(format!(
                        "Error: chat {target} is limited to forum topics {}; pass one of them as topic_id.",
                        tg_core::policy::topic_ids_text(topics)
                    ));
                }
                if let Some(only) = topics.iter().next() {
                    topic_id = only.as_i64().map_or(Value::Null, Value::from);
                }
            }
            let Some(peer) = peer_of(&entity) else {
                return Ok(other_error(TOOL));
            };
            let mut params = tg_client::IterParams {
                limit: Some(limit),
                offset_date,
                ..tg_client::IterParams::default()
            };
            if !topic_id.is_null() {
                let tid = topic_arg(&topic_id).unwrap_or(0);
                if tid <= 0 {
                    return Ok("Error: topic_id must be a positive integer.".to_owned());
                }
                if let Some(topics) = &allowed
                    && !topic_allowed(topics, tid)
                {
                    return Ok(render::topic_refusal(
                        TOOL,
                        &target,
                        topics,
                        &format!("Forum topic {tid}"),
                    ));
                }
                let Some(tid) = msg_id(tid) else {
                    return Ok(other_error(TOOL));
                };
                params.reply_to = Some(tid);
            }
            let messages = match acc.client.iter_messages(Some(peer), params).await {
                Ok(it) => it.collect().await,
                Err(e) => Err(e),
            };
            let messages = match messages {
                Ok(m) => render::keep_allowed_topics(m, &allowed),
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            let numeric = entity.marked_id().unwrap_or(0);
            let forum = is_forum(&entity);
            let mut permitted: Vec<(tg_client::Message, i64)> = Vec::new();
            for msg in messages {
                if let Some(source) = history_message_source(app, &msg, &entity) {
                    permitted.push((msg, source));
                }
            }
            let original_chat: Vec<tg_client::Message> = permitted
                .iter()
                .filter(|(_, source)| *source == numeric)
                .map(|(m, _)| m.clone())
                .collect();
            super::messages::prefetch::prefetch_transcripts(
                &acc,
                &entity,
                Some(numeric),
                &original_chat,
            )
            .await;
            let all: Vec<tg_client::Message> = permitted.iter().map(|(m, _)| m.clone()).collect();
            let fwd = render::forward_entities(&acc.client, &all).await;
            let mut records = Vec::with_capacity(permitted.len());
            let mut original = Vec::new();
            for (msg, source) in &permitted {
                let same = *source == numeric;
                let mut record =
                    render::message_to_dict_with(msg, Some(*source), forum && same, &fwd);
                if same {
                    original.push(msg.clone());
                } else {
                    record.insert("chat_id".into(), json!(source));
                }
                records.push(Value::Object(record));
            }
            let topics = render::topics_for_messages(&acc.client, &entity, &original).await;
            Ok(tg_core::sanitize::format_tool_result(
                records,
                topics_metadata(topics),
            ))
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// search_global / search_public_posts
// ---------------------------------------------------------------------------------------------

/// `messages.searchGlobal` returns at most 100 messages per request.
const SEARCH_GLOBAL_CHUNK: i64 = 100;
/// Cleared megagroups can answer with nothing but `messageEmpty`.
const SEARCH_GLOBAL_MAX_EMPTY_CHUNKS: u32 = 3;

/// Where a global search continues: after message `msg_id` of `peer`.
#[derive(Debug, Clone)]
struct SearchOffset {
    rate: i32,
    peer: enums::InputPeer,
    msg_id: i32,
}

impl SearchOffset {
    fn start() -> Self {
        Self {
            rate: 0,
            peer: enums::InputPeer::Empty,
            msg_id: 0,
        }
    }

    fn key(&self) -> (i32, Option<i64>, i32) {
        let peer = match &self.peer {
            enums::InputPeer::User(u) => Some(u.user_id),
            enums::InputPeer::Chat(c) => Some(-c.chat_id),
            enums::InputPeer::Channel(c) => Some(-1_000_000_000_000 - c.channel_id),
            _ => None,
        };
        (self.rate, peer, self.msg_id)
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// URL-safe base64 encoding, with `=` padding.
fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk.first().copied().unwrap_or(0),
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                let idx = usize::try_from((n >> (18 - 6 * i)) & 63).unwrap_or(0);
                out.push(char::from(B64.get(idx).copied().unwrap_or(b'A')));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// URL-safe base64 decoding; characters outside the alphabet are skipped.
fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let mut vals: Vec<u8> = Vec::new();
    let mut pad = 0usize;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => {
                pad += 1;
                continue;
            }
            _ => continue,
        };
        if pad > 0 {
            return None;
        }
        vals.push(v);
    }
    if !(vals.len() + pad).is_multiple_of(4) || vals.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for (i, v) in chunk.iter().enumerate() {
            n |= u32::from(*v) << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        out.extend(bytes.iter().skip(1).take(chunk.len() - 1));
    }
    Some(out)
}

/// Encodes a search offset, bound to the query and account, as a URL-safe base64 cursor.
fn encode_search_cursor(offset: &SearchOffset, query: &str, account: Option<&str>) -> String {
    let parts = match &offset.peer {
        enums::InputPeer::User(u) => json!(["user", u.user_id, u.access_hash]),
        enums::InputPeer::Channel(c) => json!(["channel", c.channel_id, c.access_hash]),
        enums::InputPeer::Chat(c) => json!(["chat", c.chat_id, 0]),
        _ => Value::Null,
    };
    let payload = json!({
        "q": query,
        "a": account.unwrap_or(""),
        "r": offset.rate,
        "p": parts,
        "i": offset.msg_id,
    });
    let raw = serde_json::to_string(&payload).unwrap_or_default();
    b64_encode(raw.as_bytes())
}

/// Decodes a search cursor; `None` when it is malformed or was made for another query or
/// account.
fn decode_search_cursor(cursor: &str, query: &str, account: Option<&str>) -> Option<SearchOffset> {
    if !cursor.is_ascii() {
        return None;
    }
    let data: Value = serde_json::from_slice(&b64_decode(cursor)?).ok()?;
    let int = |v: &Value| -> Option<i64> {
        match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => strconv::parse_int(s).and_then(|i| i.as_i64()),
            Value::Bool(b) => Some(i64::from(*b)),
            _ => None,
        }
    };
    let rate = i32::try_from(int(data.get("r")?)?).ok()?;
    let msg_id = i32::try_from(int(data.get("i")?)?).ok()?;
    let parts = data.get("p")?;
    if data.get("q")?.as_str()? != query || data.get("a")?.as_str()? != account.unwrap_or("") {
        return None;
    }
    let peer = match parts {
        Value::Null => enums::InputPeer::Empty,
        Value::Array(p) if p.len() == 3 => {
            let id = int(p.get(1)?)?;
            let hash = int(p.get(2)?)?;
            match p.first()?.as_str() {
                Some("user") => enums::InputPeer::User(Box::new(types::InputPeerUser {
                    user_id: id,
                    access_hash: hash,
                })),
                Some("channel") => enums::InputPeer::Channel(Box::new(types::InputPeerChannel {
                    channel_id: id,
                    access_hash: hash,
                })),
                Some("chat") => {
                    enums::InputPeer::Chat(Box::new(types::InputPeerChat { chat_id: id }))
                }
                _ => enums::InputPeer::Empty,
            }
        }
        _ => return None,
    };
    Some(SearchOffset { rate, peer, msg_id })
}

/// The input peer of a search chat; a peer without an access hash gives an empty peer.
fn search_input_peer(chat: Option<&Entity>) -> enums::InputPeer {
    let usable = match chat {
        Some(Entity::User(u)) => u.is_self || u.access_hash.is_some(),
        Some(Entity::Chat(enums::Chat::Channel(c))) => c.access_hash.is_some(),
        Some(_) => true,
        None => false,
    };
    chat.filter(|_| usable)
        .and_then(Entity::input_peer)
        .unwrap_or(enums::InputPeer::Empty)
}

/// The parts of a `messages.Messages` answer.
struct Answer<'a> {
    whole: bool,
    messages: &'a [enums::Message],
    users: &'a [enums::User],
    chats: &'a [enums::Chat],
    next_rate: Option<i32>,
    search_flood: Option<&'a enums::SearchPostsFlood>,
}

fn answer_of(r: &enums::messages::Messages) -> Option<Answer<'_>> {
    Some(match r {
        enums::messages::Messages::Messages(r) => Answer {
            whole: true,
            messages: &r.messages,
            users: &r.users,
            chats: &r.chats,
            next_rate: None,
            search_flood: None,
        },
        enums::messages::Messages::Slice(r) => Answer {
            whole: false,
            messages: &r.messages,
            users: &r.users,
            chats: &r.chats,
            next_rate: r.next_rate,
            search_flood: r.search_flood.as_ref(),
        },
        enums::messages::Messages::ChannelMessages(r) => Answer {
            whole: false,
            messages: &r.messages,
            users: &r.users,
            chats: &r.chats,
            next_rate: None,
            search_flood: None,
        },
        _ => return None,
    })
}

/// The optional narrowing of a global search.
#[derive(Debug, Clone, Default)]
struct GlobalFilters {
    filter: Option<enums::MessagesFilter>,
    min_date: Option<i32>,
    max_date: Option<i32>,
    scope: filters::ChatScope,
}

impl GlobalFilters {
    /// What a cursor is bound to besides the account: the query alone when nothing narrows
    /// the search (so cursors stay valid), the query and the narrowing otherwise.
    fn cursor_key(&self, query: &str) -> String {
        if self.filter.is_none()
            && self.min_date.is_none()
            && self.max_date.is_none()
            && self.scope == filters::ChatScope::All
        {
            return query.to_owned();
        }
        format!(
            "{query}\u{1f}{}|{}|{}|{}",
            self.filter
                .as_ref()
                .and_then(filters::filter_name)
                .unwrap_or(""),
            self.min_date.unwrap_or(0),
            self.max_date.unwrap_or(0),
            self.scope.name()
        )
    }
}

/// The `messages.searchGlobal` request for one chunk.
fn search_global_request(
    query: &str,
    narrow: &GlobalFilters,
    offset: &SearchOffset,
    limit: i32,
) -> functions::messages::SearchGlobal {
    let (users_only, groups_only, broadcasts_only) = narrow.scope.flags();
    functions::messages::SearchGlobal {
        broadcasts_only,
        groups_only,
        users_only,
        folder_id: None,
        community: None,
        q: query.to_owned(),
        filter: narrow
            .filter
            .clone()
            .unwrap_or(enums::MessagesFilter::InputMessagesFilterEmpty),
        min_date: narrow.min_date.unwrap_or(0),
        max_date: narrow.max_date.unwrap_or(0),
        offset_rate: offset.rate,
        offset_peer: offset.peer.clone(),
        offset_id: offset.msg_id,
        limit,
    }
}

/// One `messages.searchGlobal` request: the messages with their chats, and the next offset.
async fn search_global_chunk(
    acc: &Account,
    query: &str,
    narrow: &GlobalFilters,
    offset: &SearchOffset,
    limit: i32,
) -> Result<(Vec<tg_client::Message>, Option<SearchOffset>), ResolveError> {
    let req = search_global_request(query, narrow, offset, limit);
    let response = acc.client.invoke(&req).await?;
    let a = answer_of(&response).ok_or_else(|| ResolveError::NotFound("no messages".into()))?;
    let entities = tg_client::messages::entity_map(a.users, a.chats);
    let found: Vec<tg_client::Message> = a
        .messages
        .iter()
        .filter(|m| !matches!(m, enums::Message::Empty(_)))
        .map(|m| tg_client::Message::new(m.clone(), &entities, None))
        .collect();
    if a.messages.is_empty() || a.whole {
        return Ok((found, None));
    }
    let (last_id, peer) = if let Some(m) = found.last() {
        (m.id(), search_input_peer(m.chat.as_ref()))
    } else {
        let id = match a.messages.last() {
            Some(enums::Message::Empty(m)) => m.id,
            Some(enums::Message::Message(m)) => m.id,
            Some(enums::Message::Service(m)) => m.id,
            _ => 0,
        };
        (id, enums::InputPeer::Empty)
    };
    let next = SearchOffset {
        rate: a.next_rate.unwrap_or(0),
        peer,
        msg_id: last_id,
    };
    Ok((found, Some(next)))
}

/// The name of a chat as `search_global` shows it.
fn global_chat_name(chat: Option<&Entity>, chat_id: i64) -> String {
    let name = match chat {
        Some(Entity::User(u)) => u.first_name.clone().filter(|s| !s.is_empty()),
        Some(Entity::Chat(c)) => match c {
            enums::Chat::Chat(c) => Some(c.title.clone()),
            enums::Chat::Forbidden(c) => Some(c.title.clone()),
            enums::Chat::Channel(c) => Some(c.title.clone()),
            enums::Chat::ChannelForbidden(c) => Some(c.title.clone()),
            _ => None,
        }
        .filter(|s| !s.is_empty()),
        None => None,
    };
    sanitize_name(&name.unwrap_or_else(|| chat_id.to_string()))
}

async fn search_global(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let query: String = args.get("query")?;
    let page = int_arg(&args, "page").unwrap_or(1);
    let page_size = int_arg(&args, "page_size").unwrap_or(20);
    let cursor: Option<String> = args.get("cursor")?;
    let account = account_arg(&args);
    let filter: Option<String> = args.get("filter")?;
    let min_date: Option<String> = args.get("min_date")?;
    let max_date: Option<String> = args.get("max_date")?;
    let chat_type: Option<String> = args.get("chat_type")?;
    let narrow = match global_filters(
        filter.as_deref(),
        min_date.as_deref(),
        max_date.as_deref(),
        chat_type.as_deref(),
    ) {
        Ok(n) => n,
        Err(reply) => return Ok(reply),
    };
    Box::pin(with_account(app, account.clone(), true, |acc| {
        let (query, cursor, account, narrow) = (&query, &cursor, &account, &narrow);
        async move {
            Ok(search_global_body(
                app,
                &acc,
                query,
                narrow,
                page,
                page_size,
                cursor.as_deref(),
                account.as_deref(),
            )
            .await)
        }
    }))
    .await
}

/// The narrowing arguments of `search_global`; `Err` is the reply.
fn global_filters(
    filter: Option<&str>,
    min_date: Option<&str>,
    max_date: Option<&str>,
    chat_type: Option<&str>,
) -> Result<GlobalFilters, String> {
    let filter = filters::filter_arg(filter)?;
    let (min_date, max_date) = filters::date_range(min_date, max_date)?;
    let scope = filters::ChatScope::parse(chat_type)?;
    Ok(GlobalFilters {
        filter,
        min_date,
        max_date,
        scope,
    })
}

#[allow(clippy::too_many_arguments)]
async fn search_global_body(
    app: &App,
    acc: &Account,
    query: &str,
    narrow: &GlobalFilters,
    page: i64,
    page_size: i64,
    cursor: Option<&str>,
    account: Option<&str>,
) -> String {
    const TOOL: &str = "search_global";
    if page < 1 || !(1..=SEARCH_GLOBAL_CHUNK).contains(&page_size) {
        return other_error(TOOL);
    }
    if cursor.is_some() && page != 1 {
        return other_error(TOOL);
    }
    let cursor_key = narrow.cursor_key(query);
    let mut offset = match cursor {
        Some(c) => match decode_search_cursor(c, &cursor_key, account) {
            Some(o) => o,
            None => return other_error(TOOL),
        },
        None => SearchOffset::start(),
    };
    let (Ok(skip), Ok(size)) = (
        usize::try_from((page - 1).saturating_mul(page_size)),
        usize::try_from(page_size),
    ) else {
        return other_error(TOOL);
    };
    let wanted = skip.saturating_add(size);
    let mut found: Vec<tg_client::Message> = Vec::new();
    let mut seen: BTreeSet<(i64, i32)> = BTreeSet::new();
    let mut empty_chunks = 0;
    let mut exhausted = false;
    while found.len() < wanted {
        let limit = 100.min(wanted - found.len());
        let (chunk, next) = match search_global_chunk(
            acc,
            query,
            narrow,
            &offset,
            i32::try_from(limit).unwrap_or(100),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => return error_reply(TOOL, &e),
        };
        let chunk_len = chunk.len();
        let mut new_count = 0;
        for m in chunk {
            let key = (m.chat_id().unwrap_or(0), m.id());
            if seen.insert(key) {
                found.push(m);
                new_count += 1;
            }
        }
        empty_chunks = if chunk_len > 0 { 0 } else { empty_chunks + 1 };
        let next = match next {
            Some(n) if n.key() != offset.key() => n,
            _ => {
                exhausted = true;
                break;
            }
        };
        if (chunk_len > 0 && new_count == 0) || empty_chunks >= SEARCH_GLOBAL_MAX_EMPTY_CHUNKS {
            exhausted = true;
            break;
        }
        offset = next;
    }
    let page_messages: Vec<tg_client::Message> = found.into_iter().skip(skip).take(size).collect();
    if page_messages.is_empty() && cursor.is_none() {
        return "No messages found for this page.".to_owned();
    }
    let policy = &app.policy;
    let mut kept: Vec<(tg_client::Message, i64, Option<Entity>)> = Vec::new();
    for msg in page_messages {
        let chat_id = msg.chat_id().unwrap_or(0);
        let mut chat = msg.chat.clone();
        if chat.is_none()
            && policy.blocklist_has_names()
            && let Ok(e) = resolve_entity(acc, &Target::Id(chat_id)).await
        {
            chat = Some(e);
        }
        let core = chat.as_ref().map(core_entity);
        let ident = Some(ChatIdent::Int(chat_id));
        if policy.has_chat_policy() && !policy.is_allowed(ident, core.as_ref(), PolicyAction::Read)
        {
            continue;
        }
        let topics = policy.allowed_topics(ident, core.as_ref());
        if !render::in_allowed_topics(&msg, &topics) {
            continue;
        }
        kept.push((msg, chat_id, chat));
    }
    let all: Vec<tg_client::Message> = kept.iter().map(|(m, _, _)| m.clone()).collect();
    let fwd = render::forward_entities(&acc.client, &all).await;
    let mut records = Vec::with_capacity(kept.len());
    for (msg, chat_id, chat) in &kept {
        let mut rec = Map::new();
        rec.insert(
            "chat_name".into(),
            json!(global_chat_name(chat.as_ref(), *chat_id)),
        );
        rec.insert("chat_id".into(), json!(chat_id));
        rec.extend(render::message_to_dict_with(
            msg,
            Some(*chat_id),
            false,
            &fwd,
        ));
        records.push(Value::Object(rec));
    }
    let mut meta = Map::new();
    meta.insert(
        "next_cursor".into(),
        if exhausted {
            Value::Null
        } else {
            json!(encode_search_cursor(&offset, &cursor_key, account))
        },
    );
    meta.insert("exhausted".into(), json!(exhausted));
    tg_core::sanitize::format_tool_result(records, Some(meta))
}

/// The search quota of a `SearchPostsFlood` answer.
fn search_posts_quota(flood: &enums::SearchPostsFlood) -> Map<String, Value> {
    let mut q = Map::new();
    if let enums::SearchPostsFlood::SearchPostsFlood(f) = flood {
        q.insert("query_is_free".into(), json!(f.query_is_free));
        q.insert("total_daily".into(), json!(f.total_daily));
        q.insert("remains".into(), json!(f.remains));
        q.insert(
            "wait_till".into(),
            f.wait_till
                .filter(|&t| t != 0)
                .map_or(Value::Null, |t| json!(isoformat_utc(t.into()))),
        );
        q.insert("stars_per_paid_search".into(), json!(f.stars_amount));
    }
    q
}

async fn search_public_posts(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let query: String = args.get("query")?;
    let limit = int_arg(&args, "limit").unwrap_or(20);
    let cursor: Option<String> = args.get("cursor")?;
    let check_only = args
        .raw("check_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let account = account_arg(&args);
    Box::pin(with_account(app, account.clone(), true, |acc| {
        let (query, cursor, account) = (&query, &cursor, &account);
        async move {
            Ok(public_posts_body(
                app,
                &acc,
                query,
                limit,
                cursor.as_deref(),
                check_only,
                account.as_deref(),
            )
            .await)
        }
    }))
    .await
}

async fn public_posts_body(
    app: &App,
    acc: &Account,
    query: &str,
    limit: i64,
    cursor: Option<&str>,
    check_only: bool,
    account: Option<&str>,
) -> String {
    const TOOL: &str = "search_public_posts";
    let quota_meta = |quota: &Map<String, Value>, extra: &[(&str, &str)]| {
        let mut meta = Map::new();
        meta.insert("quota".into(), Value::Object(quota.clone()));
        for (k, v) in extra {
            meta.insert((*k).to_owned(), json!(v));
        }
        tg_core::sanitize::format_tool_result(Vec::new(), Some(meta))
    };
    if !(1..=SEARCH_GLOBAL_CHUNK).contains(&limit) {
        return other_error(TOOL);
    }
    let offset = match cursor {
        Some(c) => match decode_search_cursor(c, query, account) {
            Some(o) => o,
            None => return other_error(TOOL),
        },
        None => SearchOffset::start(),
    };
    let flood = match acc
        .client
        .invoke(&functions::channels::CheckSearchPostsFlood {
            query: Some(query.to_owned()),
        })
        .await
    {
        Ok(f) => f,
        Err(e) => return error_reply(TOOL, &ResolveError::Rpc(e)),
    };
    let mut quota = search_posts_quota(&flood);
    if check_only {
        return quota_meta(&quota, &[]);
    }
    let free = quota.get("query_is_free").and_then(Value::as_bool) == Some(true);
    let remains = quota.get("remains").and_then(Value::as_i64).unwrap_or(0);
    if !free && remains == 0 {
        return quota_meta(
            &quota,
            &[
                ("reason", "no_free_search_slots"),
                (
                    "detail",
                    "No free post-search slots left today; paid searches are not made. See quota.wait_till.",
                ),
            ],
        );
    }
    let req = functions::channels::SearchPosts {
        hashtag: None,
        query: Some(query.to_owned()),
        offset_rate: offset.rate,
        offset_peer: offset.peer.clone(),
        offset_id: offset.msg_id,
        limit: i32::try_from(limit).unwrap_or(100),
        allow_paid_stars: None,
    };
    let response = match acc.client.invoke(&req).await {
        Ok(r) => r,
        Err(tg_client::Error::Rpc(e)) if e.message == "PREMIUM_ACCOUNT_REQUIRED" => {
            return quota_meta(
                &quota,
                &[
                    ("reason", "telegram_premium_required"),
                    (
                        "detail",
                        "Public post search requires Telegram Premium on this account. Nothing was searched and no slot was used.",
                    ),
                ],
            );
        }
        Err(e) => return error_reply(TOOL, &ResolveError::Rpc(e)),
    };
    let Some(a) = answer_of(&response) else {
        return other_error(TOOL);
    };
    if let Some(f) = a.search_flood {
        quota = search_posts_quota(f);
    }
    let entities = tg_client::messages::entity_map(a.users, a.chats);
    let posts: Vec<tg_client::Message> = a
        .messages
        .iter()
        .filter(|m| !matches!(m, enums::Message::Empty(_)))
        .map(|m| tg_client::Message::new(m.clone(), &entities, None))
        .collect();
    let policy = &app.policy;
    let mut kept: Vec<&tg_client::Message> = Vec::new();
    for msg in &posts {
        let chat_id = msg.chat_id().unwrap_or(0);
        let chat = entities
            .get(&chat_id)
            .filter(|e| matches!(e, Entity::Chat(_)));
        let core = chat.map(core_entity);
        if policy.has_chat_policy()
            && !policy.is_allowed(
                Some(ChatIdent::Int(chat_id)),
                core.as_ref(),
                PolicyAction::Read,
            )
        {
            continue;
        }
        kept.push(msg);
    }
    let kept_owned: Vec<tg_client::Message> = kept.iter().map(|m| (*m).clone()).collect();
    let fwd = render::forward_entities(&acc.client, &kept_owned).await;
    let mut records = Vec::with_capacity(kept.len());
    for msg in &kept_owned {
        let chat_id = msg.chat_id().unwrap_or(0);
        let chat = entities
            .get(&chat_id)
            .filter(|e| matches!(e, Entity::Chat(_)));
        let (title, username) = match chat {
            Some(Entity::Chat(enums::Chat::Channel(c))) => {
                (Some(c.title.clone()), c.username.clone())
            }
            Some(Entity::Chat(enums::Chat::ChannelForbidden(c))) => (Some(c.title.clone()), None),
            Some(Entity::Chat(enums::Chat::Chat(c))) => (Some(c.title.clone()), None),
            Some(Entity::Chat(enums::Chat::Forbidden(c))) => (Some(c.title.clone()), None),
            _ => (None, None),
        };
        let title = title
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| chat_id.to_string());
        let (views, forwards) = msg
            .as_message()
            .map_or((None, None), |m| (m.views, m.forwards));
        let mut rec = Map::new();
        rec.insert("chat_name".into(), json!(sanitize_name(&title)));
        rec.insert("chat_id".into(), json!(chat_id));
        rec.insert("channel_username".into(), json!(username));
        rec.insert(
            "link".into(),
            username
                .as_deref()
                .filter(|u| !u.is_empty())
                .map_or(Value::Null, |u| {
                    json!(format!("https://t.me/{u}/{}", msg.id()))
                }),
        );
        rec.insert("views".into(), json!(views));
        rec.insert("forwards".into(), json!(forwards));
        rec.extend(render::message_to_dict_with(
            msg,
            Some(chat_id),
            false,
            &fwd,
        ));
        records.push(Value::Object(rec));
    }
    let next = if !posts.is_empty() && !a.whole {
        posts.last().map(|last| {
            let chat = entities.get(&last.chat_id().unwrap_or(0));
            SearchOffset {
                rate: a
                    .next_rate
                    .filter(|&r| r != 0)
                    .unwrap_or_else(|| last.date()),
                peer: search_input_peer(chat),
                msg_id: last.id(),
            }
        })
    } else {
        None
    };
    let exhausted = next.as_ref().is_none_or(|n| n.key() == offset.key());
    let mut meta = Map::new();
    meta.insert("quota".into(), Value::Object(quota));
    meta.insert(
        "next_cursor".into(),
        match (&next, exhausted) {
            (Some(n), false) => json!(encode_search_cursor(n, query, account)),
            _ => Value::Null,
        },
    );
    meta.insert("exhausted".into(), json!(exhausted));
    tg_core::sanitize::format_tool_result(records, Some(meta))
}

// ---------------------------------------------------------------------------------------------
// Exports
// ---------------------------------------------------------------------------------------------

/// The export state to start from: the earlier file when resuming, else empty. `None` when
/// the earlier file is not an object with an object under `chats`.
fn load_export_state(out: &std::path::Path, resume: bool) -> Option<Map<String, Value>> {
    let mut result = Map::new();
    if resume
        && out.exists()
        && let Ok(text) = std::fs::read_to_string(out)
        && let Ok(prior) = serde_json::from_str::<Value>(&text)
    {
        match prior {
            Value::Object(m) => result = m,
            _ => return None,
        }
    }
    match result.get("chats") {
        None => {
            result.insert("chats".into(), Value::Object(Map::new()));
        }
        Some(Value::Object(_)) => {}
        Some(_) => return None,
    }
    Some(result)
}

/// An exported chat id as a target: a number, a numeric string, or a handle.
fn export_target(raw: &Value) -> Option<Target> {
    match raw {
        Value::Number(n) => n.as_i64().map(Target::Id),
        Value::String(s) => Some(match strconv::parse_int(s).and_then(|i| i.as_i64()) {
            Some(id) => Target::Id(id),
            None => Target::Handle(s.clone()),
        }),
        _ => None,
    }
}

/// The `{"error": ...}` record of a chat the policy does not let an export read.
fn export_access_error(app: &App, target: &Target, entity: &Entity, tool: &str) -> Option<Value> {
    let core = core_entity(entity);
    let policy = &app.policy;
    if policy.has_chat_policy()
        && !policy.is_allowed(Some(target.ident()), Some(&core), PolicyAction::Read)
    {
        let err = policy.check_access(Some(target.ident()), Some(&core), PolicyAction::Read);
        return Some(json!({"error": err}));
    }
    if let Some(topics) = policy.allowed_topics(Some(target.ident()), Some(&core)) {
        return Some(json!({"error": topic_limited_tool_message(target, &topics, tool)}));
    }
    None
}

/// Writes the export file and returns the JSON summary.
fn write_export(
    out: &std::path::Path,
    result: &Map<String, Value>,
    stats: [usize; 3],
) -> Result<String, ()> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|_| ())?;
    }
    let text = jsonfmt::dumps_indent2(&Value::Object(result.clone())).map_err(|_| ())?;
    std::fs::write(out, text).map_err(|_| ())?;
    let resolved = files::resolve_lenient(out);
    let summary = json!({
        "status": "ok",
        "output_path": resolved.to_string_lossy(),
        "chats_processed": stats[0],
        "chats_skipped": stats[1],
        "messages_exported": stats[2],
    });
    jsonfmt::dumps_indent2(&summary).map_err(|_| ())
}

/// The unread count of a chat from the first 500 dialogs (0 when not found or on failure).
async fn dialog_unread_count(acc: &Account, chat_id: i64) -> i64 {
    let params = tg_client::DialogParams {
        limit: Some(500),
        ..tg_client::DialogParams::default()
    };
    let Ok(mut it) = acc.client.iter_dialogs(params).await else {
        return 0;
    };
    loop {
        match it.next().await {
            Ok(Some(d)) if d.id() == chat_id => return i64::from(d.unread_count()),
            Ok(Some(_)) => {}
            _ => return 0,
        }
    }
}

/// The export records of a batch of messages; the media label is already in every record
/// that has one.
async fn export_records(acc: &Account, batch: &[tg_client::Message], chat_id: i64) -> Vec<Value> {
    records_of(acc, batch, Some(chat_id), false).await
}

async fn export_unread_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "export_unread_messages";
    let app = ctx.state();
    let chat_ids = raw_arg(&args, "chat_ids");
    let output_path: Option<String> = args.get("output_path")?;
    let resume = args.raw("resume").and_then(Value::as_bool).unwrap_or(true);
    let ctx = &ctx;
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let (chat_ids, output_path) = (&chat_ids, &output_path);
        async move {
            let out = match super::media::files::writable(
                ctx,
                output_path.as_deref(),
                "unread_messages.json",
                TOOL,
            )
            .await
            {
                Ok(p) => p,
                Err(e) => return Ok(e),
            };
            let Some(mut result) = load_export_state(&out, resume) else {
                return Ok(other_error(TOOL));
            };
            let mut chats = take_chats(&mut result);
            let mut stats = [0usize; 3];
            let ids = chat_ids.as_array().cloned().unwrap_or_default();
            for raw in &ids {
                let Some(target) = export_target(raw) else {
                    return Ok(other_error(TOOL));
                };
                let entity = match resolve_entity(&acc, &target).await {
                    Ok(e) => e,
                    Err(e) => return Ok(error_reply(TOOL, &e)),
                };
                if let Some(refusal) = export_access_error(app, &target, &entity, TOOL) {
                    chats.insert(target.to_string(), refusal);
                    continue;
                }
                let numeric = entity.marked_id().unwrap_or(0);
                let key = numeric.to_string();
                if resume && chats.contains_key(&key) {
                    stats[1] += 1;
                    continue;
                }
                let unread = dialog_unread_count(&acc, numeric).await;
                let mut exported: Vec<Value> = Vec::new();
                let mut collected: i64 = 0;
                let Some(peer) = peer_of(&entity) else {
                    return Ok(other_error(TOOL));
                };
                // With nothing unread the history is not walked at all; every pass either
                // ends the loop or advances `collected`.
                while unread != 0 && collected < unread {
                    let params = tg_client::IterParams {
                        limit: Some(100.min((unread - collected).max(1))),
                        add_offset: i32::try_from(collected).unwrap_or(i32::MAX),
                        ..tg_client::IterParams::default()
                    };
                    let batch = match acc.client.iter_messages(Some(peer), params).await {
                        Ok(it) => it.collect().await,
                        Err(e) => Err(e),
                    };
                    let batch = match batch {
                        Ok(b) => b,
                        Err(e) => return Ok(error_reply(TOOL, &e)),
                    };
                    if batch.is_empty() {
                        break;
                    }
                    exported.extend(export_records(&acc, &batch, numeric).await);
                    let n = i64::try_from(batch.len()).unwrap_or(i64::MAX);
                    collected += n;
                    if n < 100 || collected >= unread {
                        break;
                    }
                }
                let count = exported.len();
                chats.insert(
                    key,
                    json!({
                        "chat_id": numeric,
                        "unread_count_at_export": unread,
                        "messages_exported": count,
                        "messages": exported,
                    }),
                );
                stats[0] += 1;
                stats[2] += count;
            }
            put_chats(&mut result, chats);
            Ok(write_export(&out, &result, stats).unwrap_or_else(|()| other_error(TOOL)))
        }
    }))
    .await
}

/// Takes the `chats` object out of an export state, leaving its key in place.
fn take_chats(result: &mut Map<String, Value>) -> Map<String, Value> {
    match result.get_mut("chats") {
        Some(Value::Object(m)) => std::mem::take(m),
        _ => Map::new(),
    }
}

/// Puts the `chats` object back where [`take_chats`] found it.
fn put_chats(result: &mut Map<String, Value>, chats: Map<String, Value>) {
    result.insert("chats".into(), Value::Object(chats));
}

/// The title `export_chat_history` stores for a chat.
fn export_chat_title(entity: &Entity, numeric: i64) -> String {
    let (title, username, first, last) = match entity {
        Entity::User(u) => (
            None,
            u.username.clone(),
            u.first_name.clone(),
            u.last_name.clone(),
        ),
        Entity::Chat(c) => match c {
            enums::Chat::Chat(c) => (Some(c.title.clone()), None, None, None),
            enums::Chat::Forbidden(c) => (Some(c.title.clone()), None, None, None),
            enums::Chat::Channel(c) => (Some(c.title.clone()), c.username.clone(), None, None),
            enums::Chat::ChannelForbidden(c) => (Some(c.title.clone()), None, None, None),
            _ => (None, None, None, None),
        },
    };
    if let Some(t) = title.filter(|t| !t.is_empty()) {
        return t;
    }
    if let Some(u) = username.filter(|u| !u.is_empty()) {
        return u;
    }
    let full = format!("{} {}", first.unwrap_or_default(), last.unwrap_or_default());
    let full = strconv::strip(&full);
    if full.is_empty() {
        numeric.to_string()
    } else {
        full.to_owned()
    }
}

async fn export_chat_history(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "export_chat_history";
    let app = ctx.state();
    let chat_id = raw_arg(&args, "chat_id");
    let output_path: Option<String> = args.get("output_path")?;
    let resume = args.raw("resume").and_then(Value::as_bool).unwrap_or(true);
    let limit = int_arg(&args, "limit");
    let offset_date: Option<String> = args.get("offset_date")?;
    let ctx = &ctx;
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let (chat_id, output_path, offset_date) = (&chat_id, &output_path, &offset_date);
        async move {
            let out = match super::media::files::writable(ctx, output_path.as_deref(), "chat_history.json", TOOL)
                .await
            {
                Ok(p) => p,
                Err(e) => return Ok(e),
            };
            let mut parsed_offset = None;
            if let Some(od) = offset_date.as_deref().filter(|s| !s.is_empty()) {
                if let Some((dt, _)) = tg_core::time::parse_isoformat(&od.replace('Z', "+00:00")) {
                    parsed_offset = Some(tl_date(dt.msg_timestamp()));
                } else if let Some(day) = utc_day(od) {
                    parsed_offset = Some(tl_date(day));
                } else {
                    return Ok(format!(
                        "Error: offset_date must be in ISO format (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS), got '{od}'."
                    ));
                }
            }
            if limit.is_some_and(|l| l <= 0) {
                return Ok("Error: limit must be a positive integer.".to_owned());
            }
            let Some(mut result) = load_export_state(&out, resume) else {
                return Ok(other_error(TOOL));
            };
            let mut chats = take_chats(&mut result);
            let mut stats = [0usize; 3];
            let list = match chat_id {
                Value::Array(a) => a.clone(),
                other => vec![other.clone()],
            };
            for raw in &list {
                let Some(target) = export_target(raw) else {
                    return Ok(other_error(TOOL));
                };
                let entity = match resolve_entity(&acc, &target).await {
                    Ok(e) => e,
                    Err(e) => return Ok(error_reply(TOOL, &e)),
                };
                if let Some(refusal) = export_access_error(app, &target, &entity, TOOL) {
                    chats.insert(target.to_string(), refusal);
                    continue;
                }
                let numeric = entity.marked_id().unwrap_or(0);
                let key = numeric.to_string();
                if resume && chats.contains_key(&key) {
                    stats[1] += 1;
                    continue;
                }
                let Some(peer) = peer_of(&entity) else {
                    return Ok(other_error(TOOL));
                };
                let mut exported: Vec<Value> = Vec::new();
                let mut collected: i64 = 0;
                let mut offset_id: i32 = 0;
                let max = limit.unwrap_or(i64::MAX);
                while collected < max {
                    let batch_limit = 100.min(max - collected);
                    let params = tg_client::IterParams {
                        limit: Some(batch_limit),
                        offset_id: offset_id.max(0),
                        offset_date: if offset_id == 0 { parsed_offset } else { None },
                        ..tg_client::IterParams::default()
                    };
                    let batch = match acc.client.iter_messages(Some(peer), params).await {
                        Ok(it) => it.collect().await,
                        Err(e) => Err(e),
                    };
                    let batch = match batch {
                        Ok(b) => b,
                        Err(e) => return Ok(error_reply(TOOL, &e)),
                    };
                    if batch.is_empty() {
                        break;
                    }
                    exported.extend(export_records(&acc, &batch, numeric).await);
                    let n = i64::try_from(batch.len()).unwrap_or(i64::MAX);
                    collected += n;
                    offset_id = batch.last().map_or(0, tg_client::Message::id);
                    if n < batch_limit || offset_id == 0 {
                        break;
                    }
                }
                let count = exported.len();
                chats.insert(
                    key,
                    json!({
                        "chat_id": numeric,
                        "chat_title": export_chat_title(&entity, numeric),
                        "messages_exported": count,
                        "messages": exported,
                    }),
                );
                stats[0] += 1;
                stats[2] += count;
            }
            put_chats(&mut result, chats);
            Ok(write_export(&out, &result, stats).unwrap_or_else(|()| other_error(TOOL)))
        }
    }))
    .await
}

/// `InputReplyToMessage(reply_to_msg_id, top_msg_id)`.
fn reply_to_message(reply_to_msg_id: i32, top_msg_id: Option<i32>) -> enums::InputReplyTo {
    enums::InputReplyTo::Message(Box::new(types::InputReplyToMessage {
        reply_to_msg_id,
        top_msg_id,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_option_parsing() {
        assert_eq!(
            poll_options(&json!("a, b ,c")).ok(),
            Some(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()])
        );
        assert_eq!(
            poll_options(&json!("[\"x\", \"y\"]")).ok(),
            Some(vec!["x".to_owned(), "y".to_owned()])
        );
        assert_eq!(
            poll_options(&json!([{"text": "1"}, {"foo": "", "bar": 2}])).ok(),
            Some(vec!["1".to_owned(), "2".to_owned()])
        );
        assert_eq!(
            poll_options(&json!(["a", "a"])).err(),
            Some("Error: Poll options must be unique.")
        );
        assert_eq!(
            poll_options(&json!(["a"])).err(),
            Some("Error: Poll must have at least 2 options.")
        );
    }

    #[test]
    fn emoji_and_links() {
        let entities = vec![
            enums::MessageEntity::CustomEmoji(Box::new(types::MessageEntityCustomEmoji {
                offset: 0,
                length: 2,
                document_id: 5,
            })),
            enums::MessageEntity::TextUrl(Box::new(types::MessageEntityTextUrl {
                offset: 3,
                length: 4,
                url: "https://x.y".into(),
            })),
        ];
        let text = "\u{1f600} link";
        assert_eq!(
            Value::Object(custom_emoji_meta(text, &entities)),
            json!({"custom_emojis": [{"emoji": "\u{1f600}", "id": "5"}]})
        );
        assert_eq!(
            Value::Object(link_meta(text, &entities)),
            json!({"links": [{"text": "link", "url": "https://x.y"}]})
        );
    }

    #[test]
    fn day_bounds() {
        assert_eq!(utc_day("1970-01-02"), Some(86_400));
        assert_eq!(utc_day("2024-2-29"), Some(1_709_164_800));
        assert_eq!(utc_day("2023-02-29"), None);
        assert_eq!(utc_day("2024-13-01"), None);
        assert_eq!(utc_day("24-01-01"), None);
        assert_eq!(utc_day("2024-01-01x"), None);
    }

    #[test]
    fn search_cursor_round_trip() {
        assert_eq!(b64_encode(b"ab"), "YWI=");
        assert_eq!(b64_decode("YWI=").as_deref(), Some(&b"ab"[..]));
        let offset = SearchOffset {
            rate: 7,
            peer: enums::InputPeer::Channel(Box::new(types::InputPeerChannel {
                channel_id: 5,
                access_hash: -9,
            })),
            msg_id: 42,
        };
        let cursor = encode_search_cursor(&offset, "q\u{e9}", Some("work"));
        let raw = b64_decode(&cursor).unwrap_or_default();
        assert_eq!(
            String::from_utf8(raw).unwrap_or_default(),
            "{\"q\":\"q\u{e9}\",\"a\":\"work\",\"r\":7,\"p\":[\"channel\",5,-9],\"i\":42}"
        );
        let back = decode_search_cursor(&cursor, "q\u{e9}", Some("work"));
        assert_eq!(
            back.map(|o| o.key()),
            Some((7, Some(-1_000_000_000_005), 42))
        );
        assert!(decode_search_cursor(&cursor, "other", Some("work")).is_none());
        assert!(decode_search_cursor("!!", "q", None).is_none());
    }

    #[test]
    fn global_search_narrowing() {
        let plain = GlobalFilters::default();
        assert_eq!(plain.cursor_key("cats"), "cats");
        let req = search_global_request("cats", &plain, &SearchOffset::start(), 20);
        assert!(!req.users_only && !req.groups_only && !req.broadcasts_only);
        assert_eq!(req.filter, enums::MessagesFilter::InputMessagesFilterEmpty);
        assert_eq!((req.min_date, req.max_date, req.limit), (0, 0, 20));

        let narrow = global_filters(Some("photos"), Some("2024-05-06"), None, Some("channels"))
            .unwrap_or_default();
        let req = search_global_request("", &narrow, &SearchOffset::start(), 5);
        assert!(req.broadcasts_only && !req.users_only && !req.groups_only);
        assert_eq!(req.filter, enums::MessagesFilter::InputMessagesFilterPhotos);
        assert_eq!((req.min_date, req.max_date), (1_714_953_600, 0));
        assert_eq!(
            narrow.cursor_key("q"),
            "q\u{1f}photos|1714953600|0|channels"
        );
        // A cursor made for another narrowing does not continue this one.
        let cursor = encode_search_cursor(&SearchOffset::start(), &narrow.cursor_key("q"), None);
        assert!(decode_search_cursor(&cursor, "q", None).is_none());
        assert!(decode_search_cursor(&cursor, &narrow.cursor_key("q"), None).is_some());

        let users =
            global_filters(None, None, Some("2024-05-06"), Some("users")).unwrap_or_default();
        let req = search_global_request("x", &users, &SearchOffset::start(), 1);
        assert!(req.users_only && !req.broadcasts_only);
        assert_eq!(req.max_date, 1_715_040_000);
        assert!(global_filters(Some("nope"), None, None, None).is_err());
        assert!(global_filters(None, None, None, Some("bots")).is_err());
        assert!(global_filters(None, Some("x"), None, None).is_err());
    }

    #[test]
    fn quiz_arguments() {
        assert_eq!(quiz_answer(false, None, None, 3), Ok(None));
        assert_eq!(quiz_answer(false, None, Some("  "), 3), Ok(None));
        assert!(quiz_answer(false, Some(1), None, 3).is_err());
        assert!(quiz_answer(false, None, Some("why"), 3).is_err());
        assert_eq!(
            quiz_answer(true, None, None, 3),
            Err(
                "Error: A quiz needs correct_option, the zero-based index of the right answer."
                    .to_owned()
            )
        );
        assert_eq!(
            quiz_answer(true, Some(3), None, 3),
            Err(
                "Error: correct_option must be between 0 and 2 (indices are zero-based)."
                    .to_owned()
            )
        );
        assert!(quiz_answer(true, Some(-1), None, 3).is_err());
        assert!(quiz_answer(true, Some(0), Some(&"x".repeat(201)), 3).is_err());
        let q = quiz_answer(true, Some(2), Some(" Because. "), 3);
        assert_eq!(
            q,
            Ok(Some(QuizAnswer {
                correct: 2,
                explanation: Some("Because.".to_owned()),
            }))
        );
    }

    #[test]
    fn new_poll_answers_let_telegram_number_them() {
        let answers = poll_answers(&["3".to_owned(), "4".to_owned()]);
        assert_eq!(answers.len(), 2);
        assert!(
            answers
                .iter()
                .all(|a| matches!(a, enums::PollAnswer::InputPollAnswer(_)))
        );
    }

    #[test]
    fn quiz_media() {
        let poll = || {
            enums::Poll::Poll(Box::new(types::Poll {
                id: 1,
                closed: false,
                public_voters: false,
                multiple_choice: false,
                quiz: true,
                open_answers: false,
                revoting_disabled: false,
                shuffle_answers: false,
                hide_results_until_close: false,
                creator: false,
                subscribers_only: false,
                question: enums::TextWithEntities::TextWithEntities(Box::new(
                    types::TextWithEntities {
                        text: "q".into(),
                        entities: Vec::new(),
                    },
                )),
                answers: Vec::new(),
                close_period: None,
                close_date: None,
                countries_iso2: None,
                hash: 0,
            }))
        };
        let quiz = QuizAnswer {
            correct: 1,
            explanation: Some("why".into()),
        };
        let enums::InputMedia::Poll(m) = poll_media(poll(), Some(quiz)) else {
            panic!("not a poll");
        };
        assert_eq!(m.correct_answers, Some(vec![1]));
        assert_eq!(m.solution.as_deref(), Some("why"));
        assert_eq!(m.solution_entities, Some(Vec::new()));
        let quiz = QuizAnswer {
            correct: 0,
            explanation: None,
        };
        let enums::InputMedia::Poll(m) = poll_media(poll(), Some(quiz)) else {
            panic!("not a poll");
        };
        assert_eq!(m.correct_answers, Some(vec![0]));
        assert!(m.solution.is_none() && m.solution_entities.is_none());
        let enums::InputMedia::Poll(m) = poll_media(poll(), None) else {
            panic!("not a poll");
        };
        assert!(m.correct_answers.is_none() && m.solution.is_none());
    }
}
