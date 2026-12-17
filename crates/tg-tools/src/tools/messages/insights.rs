//! Reading more about messages: `translate_messages`, `get_unread_mentions`,
//! `get_unread_reactions`, `get_post_comments`, `get_poll_results`, `get_message_read_time`,
//! `get_media_counts` and `get_message_views`.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use tg_client::messages::{entity_map, marked_peer_id};
use tg_client::{Entity, IterParams, Message, ResolveError};
use tg_core::errors::{is_premium_rpc_error, privacy_refusal};
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::{
    MESSAGE_BODY_MAX_LENGTH, format_tool_result, sanitize_name, sanitize_user_content,
};
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::common::{chat_arg, raw_arg};
use super::filters::{FILTER_NAMES, filter_name, messages_filter};
use super::read::{entity_ref, read_refusal, target_value};
use super::render;
use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, with_account,
};
use crate::runtime::Account;

/// Registers the tools of this file.
pub(super) fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("translate_messages", translate_messages)?;
    reg.register("get_unread_mentions", get_unread_mentions)?;
    reg.register("get_unread_reactions", get_unread_reactions)?;
    reg.register("get_post_comments", get_post_comments)?;
    reg.register("get_poll_results", get_poll_results)?;
    reg.register("get_message_read_time", get_message_read_time)?;
    reg.register("get_media_counts", get_media_counts)?;
    reg.register("get_message_views", get_message_views)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Most items one listing returns.
pub(crate) const MAX_LIMIT: i64 = 100;

/// Validates `chat_id`, resolves it and applies the chat policy for `action`. `Err` is the
/// reply.
pub(crate) async fn open_chat(
    app: &App,
    acc: &Account,
    tool: &str,
    args: &Args,
    action: PolicyAction,
) -> Result<(Target, Entity), String> {
    let target = chat_arg(app, acc, tool, "chat_id", &raw_arg(args, "chat_id"), action).await?;
    let entity = resolve_entity(acc, &target)
        .await
        .map_err(|e| error_reply(tool, &e))?;
    match action {
        PolicyAction::Read => {
            if let Some(refusal) = read_refusal(app, tool, &target, &entity) {
                return Err(refusal);
            }
        }
        PolicyAction::Write => {
            if app.policy.allowlist_enabled() {
                let core = core_entity(&entity);
                if let Some(err) =
                    app.policy
                        .check_access(Some(target.ident()), Some(&core), action)
                {
                    return Err(privacy_refusal(tool, Some(&err)));
                }
            }
        }
    }
    Ok((target, entity))
}

/// The input peer of a resolved chat.
pub(crate) fn input_of(entity: &Entity) -> Result<enums::InputPeer, ResolveError> {
    entity
        .input_peer()
        .ok_or_else(|| ResolveError::NotFound("Cannot get input peer".into()))
}

/// The RPC error text of a client error.
pub(crate) fn rpc_message(e: &ResolveError) -> Option<&str> {
    match e {
        ResolveError::Rpc(tg_client::Error::Rpc(r)) => Some(&r.message),
        _ => None,
    }
}

/// A `limit` argument within `1..=MAX_LIMIT`; `Err` is the reply.
pub(crate) fn limit_arg(args: &Args, default: i64) -> Result<i32, String> {
    let limit = args.raw("limit").and_then(Value::as_i64).unwrap_or(default);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(format!("Error: limit must be between 1 and {MAX_LIMIT}."));
    }
    i32::try_from(limit).map_err(|_| format!("Error: limit must be between 1 and {MAX_LIMIT}."))
}

/// A positive message id argument; `Err` is the reply.
pub(crate) fn message_id_arg(args: &Args, name: &str) -> Result<i32, String> {
    args.raw(name)
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| format!("Error: {name} must be a positive message ID."))
}

/// A non-empty list of message ids (at most [`MAX_LIMIT`]); `Err` is the reply.
pub(crate) fn message_ids_arg(args: &Args, name: &str) -> Result<Vec<i32>, String> {
    let bad = || format!("Error: {name} must be a list of 1 to {MAX_LIMIT} positive message IDs.");
    let items = args.raw(name).and_then(Value::as_array).ok_or_else(bad)?;
    if items.is_empty() || items.len() > 100 {
        return Err(bad());
    }
    items
        .iter()
        .map(|v| {
            v.as_i64()
                .filter(|id| *id > 0)
                .and_then(|id| i32::try_from(id).ok())
        })
        .collect::<Option<Vec<i32>>>()
        .ok_or_else(bad)
}

/// An optional positive `topic_id`; `Err` is the reply.
pub(crate) fn opt_topic_arg(args: &Args) -> Result<Option<i32>, String> {
    match args.raw("topic_id") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .filter(|t| *t > 0)
            .and_then(|t| i32::try_from(t).ok())
            .map(Some)
            .ok_or_else(|| "Error: topic_id must be a positive integer.".to_owned()),
    }
}

/// The messages of a `messages.Messages` answer, with their senders and chats.
pub(crate) fn messages_of(
    answer: enums::messages::Messages,
    input_chat: Option<&enums::InputPeer>,
) -> Vec<Message> {
    let (raws, users, chats) = match answer {
        enums::messages::Messages::Messages(m) => (m.messages, m.users, m.chats),
        enums::messages::Messages::Slice(m) => (m.messages, m.users, m.chats),
        enums::messages::Messages::ChannelMessages(m) => (m.messages, m.users, m.chats),
        _ => return Vec::new(),
    };
    let entities = entity_map(&users, &chats);
    raws.into_iter()
        .filter(|m| !matches!(m, enums::Message::Empty(_)))
        .map(|m| Message::new(m, &entities, input_chat.cloned()))
        .collect()
}

/// The JSON records of messages of one chat, forward origins included.
pub(crate) async fn records_of(
    acc: &Account,
    messages: &[Message],
    chat_id: Option<i64>,
    forum: bool,
) -> Vec<Value> {
    let fwd = render::forward_entities(&acc.client, messages).await;
    messages
        .iter()
        .map(|m| Value::Object(render::message_to_dict_with(m, chat_id, forum, &fwd)))
        .collect()
}

/// Text of a `TextWithEntities`.
fn text_of(t: &enums::TextWithEntities) -> &str {
    match t {
        enums::TextWithEntities::TextWithEntities(t) => &t.text,
        _ => "",
    }
}

// ---------------------------------------------------------------------------------------------
// translate_messages
// ---------------------------------------------------------------------------------------------

/// What `translate_messages` translates.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TranslateSource {
    /// Messages of the `chat_id` chat.
    Messages(Vec<i32>),
    /// Free text.
    Text(String),
}

/// The source of a translation from the arguments; `Err` is the reply.
fn translate_source(
    has_chat: bool,
    ids: Option<&Value>,
    text: Option<&str>,
) -> Result<TranslateSource, String> {
    let usage = "Error: Pass either chat_id with message_ids, or text.";
    let text = text.filter(|t| !t.trim().is_empty());
    let has_ids = ids.is_some_and(|v| !v.is_null());
    match (has_chat, has_ids, text) {
        (false, false, Some(t)) => Ok(TranslateSource::Text(t.to_owned())),
        (true, true, None) => {
            let mut map = serde_json::Map::new();
            map.insert("message_ids".into(), ids.cloned().unwrap_or(Value::Null));
            message_ids_arg(&Args::from_validated(map), "message_ids")
                .map(TranslateSource::Messages)
        }
        _ => Err(usage.to_owned()),
    }
}

/// A language code such as `en` or `pt-br`; `Err` is the reply.
fn lang_arg(value: &str) -> Result<String, String> {
    let code = value.trim();
    let ok = (2..=10).contains(&code.len())
        && code
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '-' || c == '_');
    if ok {
        Ok(code.to_ascii_lowercase())
    } else {
        Err("Error: to_lang must be a language code such as 'en', 'de' or 'pt-br'.".to_owned())
    }
}

/// The `messages.translateText` request.
fn translate_request(
    peer: Option<enums::InputPeer>,
    source: &TranslateSource,
    to_lang: &str,
) -> functions::messages::TranslateText {
    let (peer, id, text) = match source {
        TranslateSource::Messages(ids) => (peer, Some(ids.clone()), None),
        TranslateSource::Text(t) => (
            None,
            None,
            Some(vec![enums::TextWithEntities::TextWithEntities(Box::new(
                types::TextWithEntities {
                    text: t.clone(),
                    entities: Vec::new(),
                },
            ))]),
        ),
    };
    functions::messages::TranslateText {
        peer,
        id,
        text,
        to_lang: to_lang.to_owned(),
        tone: None,
    }
}

/// The JSON answer of a translation.
fn translation_result(
    source: &TranslateSource,
    to_lang: &str,
    answer: &enums::messages::TranslatedText,
) -> String {
    let results: &[enums::TextWithEntities] = match answer {
        enums::messages::TranslatedText::TranslateResult(r) => &r.result,
        _ => &[],
    };
    let texts: Vec<String> = results
        .iter()
        .map(|t| sanitize_user_content(Some(text_of(t)), MESSAGE_BODY_MAX_LENGTH, true))
        .collect();
    let payload = match source {
        TranslateSource::Text(_) => json!({
            "to_lang": to_lang,
            "text": texts.first().cloned().unwrap_or_default(),
        }),
        TranslateSource::Messages(ids) => {
            let items: Vec<Value> = ids
                .iter()
                .zip(texts)
                .map(|(id, text)| json!({"message_id": id, "text": text}))
                .collect();
            json!({"to_lang": to_lang, "translations": items})
        }
    };
    tg_core::json::dumps_value(&payload)
}

async fn translate_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "translate_messages";
        let to_lang: String = args.get("to_lang")?;
        let to_lang = match lang_arg(&to_lang) {
            Ok(l) => l,
            Err(reply) => return Ok(reply),
        };
        let has_chat = args.raw("chat_id").is_some_and(|v| !v.is_null());
        let source = match translate_source(
            has_chat,
            args.raw("message_ids"),
            args.raw("text").and_then(Value::as_str),
        ) {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        };
        let peer = if has_chat {
            match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
                Ok((_, entity)) => match input_of(&entity) {
                    Ok(p) => Some(p),
                    Err(e) => return Ok(error_reply(TOOL, &e)),
                },
                Err(reply) => return Ok(reply),
            }
        } else {
            None
        };
        let req = translate_request(peer, &source, &to_lang);
        let reply = match acc.client.invoke(&req).await.map_err(ResolveError::from) {
            Ok(answer) => translation_result(&source, &to_lang, &answer),
            Err(e) => match rpc_message(&e) {
                Some("TO_LANG_INVALID") => format!(
                    "Error: Telegram cannot translate to '{to_lang}'. Use a language code such \
                     as 'en', 'de' or 'pt-br'."
                ),
                Some(m) if is_premium_rpc_error(m) => "Error: Telegram allows translating these \
                     messages only with Telegram Premium on this account."
                    .to_owned(),
                _ => error_reply(TOOL, &e),
            },
        };
        Ok(reply)
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// get_unread_mentions / get_unread_reactions
// ---------------------------------------------------------------------------------------------

/// Which unread items a tool lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unread {
    Mentions,
    Reactions,
}

impl Unread {
    const fn tool(self) -> &'static str {
        match self {
            Self::Mentions => "get_unread_mentions",
            Self::Reactions => "get_unread_reactions",
        }
    }

    const fn noun(self) -> &'static str {
        match self {
            Self::Mentions => "mentions",
            Self::Reactions => "reactions",
        }
    }
}

/// `messages.getUnreadMentions`.
fn unread_mentions_request(
    peer: enums::InputPeer,
    top_msg_id: Option<i32>,
    limit: i32,
) -> functions::messages::GetUnreadMentions {
    functions::messages::GetUnreadMentions {
        peer,
        top_msg_id,
        offset_id: 0,
        add_offset: 0,
        limit,
        max_id: 0,
        min_id: 0,
    }
}

/// `messages.getUnreadReactions`.
fn unread_reactions_request(
    peer: enums::InputPeer,
    top_msg_id: Option<i32>,
    limit: i32,
) -> functions::messages::GetUnreadReactions {
    functions::messages::GetUnreadReactions {
        peer,
        top_msg_id,
        saved_peer_id: None,
        offset_id: 0,
        add_offset: 0,
        limit,
        max_id: 0,
        min_id: 0,
    }
}

/// Telegram reads unread marks in steps; this bounds the loop.
const MAX_READ_STEPS: usize = 20;

/// Marks the chat's unread mentions or reactions as read, step by step.
async fn mark_unread_read(
    acc: &Account,
    kind: Unread,
    peer: &enums::InputPeer,
    top_msg_id: Option<i32>,
) -> Result<(), ResolveError> {
    let channel = match peer {
        enums::InputPeer::Channel(c) => Some(c.channel_id),
        _ => None,
    };
    for _ in 0..MAX_READ_STEPS {
        let answer = match kind {
            Unread::Mentions => {
                acc.client
                    .invoke(&functions::messages::ReadMentions {
                        peer: peer.clone(),
                        top_msg_id,
                    })
                    .await?
            }
            Unread::Reactions => {
                acc.client
                    .invoke(&functions::messages::ReadReactions {
                        peer: peer.clone(),
                        top_msg_id,
                        saved_peer_id: None,
                    })
                    .await?
            }
        };
        let enums::messages::AffectedHistory::AffectedHistory(a) = answer else {
            break;
        };
        acc.client
            .feed_own_updates(&super::manage::affected_update(channel, a.pts, a.pts_count));
        if a.offset <= 0 {
            break;
        }
    }
    Ok(())
}

async fn get_unread_mentions(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    unread_tool(ctx, args, Unread::Mentions).await
}

async fn get_unread_reactions(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    unread_tool(ctx, args, Unread::Reactions).await
}

async fn unread_tool(ctx: ToolContext<App>, args: Args, kind: Unread) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    let mark_read = args
        .raw("mark_read")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    with_account(app, account_arg(args), !mark_read, |acc| async move {
        let tool = kind.tool();
        let (limit, topic) = match (limit_arg(args, 50), opt_topic_arg(args)) {
            (Ok(l), Ok(t)) => (l, t),
            (Err(reply), _) | (_, Err(reply)) => return Ok(reply),
        };
        let action = if mark_read {
            PolicyAction::Write
        } else {
            PolicyAction::Read
        };
        let (target, entity) = match open_chat(app, &acc, tool, args, action).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let chat_id = entity.marked_id();
        if mark_read && let Some(err) = app.policy.read_status_error(chat_id.unwrap_or(0)) {
            return Ok(err.to_owned());
        }
        let result = async {
            let peer = input_of(&entity)?;
            let answer = match kind {
                Unread::Mentions => {
                    acc.client
                        .invoke(&unread_mentions_request(peer.clone(), topic, limit))
                        .await?
                }
                Unread::Reactions => {
                    acc.client
                        .invoke(&unread_reactions_request(peer.clone(), topic, limit))
                        .await?
                }
            };
            let messages = messages_of(answer, Some(&peer));
            if mark_read {
                mark_unread_read(&acc, kind, &peer, topic).await?;
            }
            let records = records_of(&acc, &messages, chat_id, render::is_forum(&entity)).await;
            let mut meta = Map::new();
            meta.insert("chat_id".into(), target_value(&target));
            meta.insert("count".into(), json!(records.len()));
            meta.insert("marked_read".into(), json!(mark_read));
            Ok::<_, ResolveError>(format_tool_result(records, Some(meta)))
        }
        .await;
        Ok(result.unwrap_or_else(|e| {
            if rpc_message(&e) == Some("PEER_ID_INVALID") {
                format!(
                    "Error: Telegram keeps no unread {} for chat {target}.",
                    kind.noun()
                )
            } else {
                error_reply(tool, &e)
            }
        }))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// get_post_comments
// ---------------------------------------------------------------------------------------------

/// The discussion group and thread of a channel post: `(group id, group entity)`.
fn discussion_chat(
    answer: &enums::messages::DiscussionMessage,
) -> Option<(i64, Option<Entity>, i32)> {
    let enums::messages::DiscussionMessage::DiscussionMessage(d) = answer else {
        return None;
    };
    let first = d.messages.iter().find_map(|m| match m {
        enums::Message::Message(m) => Some((m.peer_id.clone(), m.id)),
        _ => None,
    })?;
    let id = marked_peer_id(&first.0)?;
    let entities = entity_map(&d.users, &d.chats);
    Some((id, entities.get(&id).cloned(), first.1))
}

/// Whether the policy lets the comments of a discussion group be read; `Err` is the refusal.
fn discussion_allowed(
    app: &App,
    tool: &str,
    group_id: i64,
    group: Option<&Entity>,
) -> Result<(), String> {
    let policy = &app.policy;
    if !policy.has_chat_policy() {
        return Ok(());
    }
    let core = group.map(core_entity);
    if policy.is_allowed(
        Some(ChatIdent::Int(group_id)),
        core.as_ref(),
        PolicyAction::Read,
    ) {
        return Ok(());
    }
    Err(privacy_refusal(
        tool,
        Some(&format!(
            "The comments live in discussion group {group_id}, which the chat policy does not \
             allow."
        )),
    ))
}

async fn get_post_comments(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_post_comments";
        let (message_id, limit) = match (message_id_arg(args, "message_id"), limit_arg(args, 20)) {
            (Ok(m), Ok(l)) => (m, l),
            (Err(reply), _) | (_, Err(reply)) => return Ok(reply),
        };
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let no_thread = || {
            format!(
                "Error: Message {message_id} in chat {target} has no comments: comments are \
                 off, or it is not a channel post."
            )
        };
        let result = async {
            let peer = input_of(&entity)?;
            let discussion = acc
                .client
                .invoke(&functions::messages::GetDiscussionMessage {
                    peer,
                    msg_id: message_id,
                })
                .await?;
            let Some((group_id, group, thread_id)) = discussion_chat(&discussion) else {
                return Ok(no_thread());
            };
            if let Err(refusal) = discussion_allowed(app, TOOL, group_id, group.as_ref()) {
                return Ok(refusal);
            }
            let params = IterParams {
                limit: Some(i64::from(limit)),
                reply_to: Some(message_id),
                ..IterParams::default()
            };
            let mut it = acc
                .client
                .iter_messages(Some(entity_ref(&entity)), params)
                .await?;
            let mut comments = Vec::new();
            while let Some(m) = it.next().await? {
                comments.push(m);
            }
            let total = it.total;
            let records = records_of(&acc, &comments, Some(group_id), false).await;
            let mut meta = Map::new();
            meta.insert("post_id".into(), json!(message_id));
            meta.insert("discussion_chat_id".into(), json!(group_id));
            meta.insert("discussion_message_id".into(), json!(thread_id));
            meta.insert("total".into(), json!(total));
            Ok::<_, ResolveError>(format_tool_result(records, Some(meta)))
        }
        .await;
        Ok(result.unwrap_or_else(|e| match rpc_message(&e) {
            Some("MSG_ID_INVALID" | "MESSAGE_ID_INVALID" | "CHANNEL_INVALID") => no_thread(),
            _ => error_reply(TOOL, &e),
        }))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// get_poll_results
// ---------------------------------------------------------------------------------------------

/// Most voters listed per option.
const MAX_VOTERS: i64 = 50;

/// The poll of a message: the poll and its results.
fn poll_of(msg: &Message) -> Option<(&types::Poll, &enums::PollResults)> {
    match &msg.as_message()?.media {
        Some(enums::MessageMedia::Poll(p)) => match &p.poll {
            enums::Poll::Poll(poll) => Some((poll, &p.results)),
            _ => None,
        },
        _ => None,
    }
}

/// The newer results of a poll from a `messages.getPollResults` answer.
fn updated_results(updates: &enums::Updates, poll_id: i64) -> Option<enums::PollResults> {
    let list: &[enums::Update] = match updates {
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => return None,
    };
    list.iter().find_map(|u| match u {
        enums::Update::MessagePoll(p) if p.poll_id == poll_id => Some(p.results.clone()),
        _ => None,
    })
}

/// Whether `results` carries per-option vote counts.
fn has_counts(results: &enums::PollResults) -> bool {
    matches!(results, enums::PollResults::PollResults(r)
        if r.results.as_ref().is_some_and(|v| !v.is_empty()))
}

/// The summary of a poll: question, flags and per-option counts.
fn poll_summary(
    message_id: i32,
    poll: &types::Poll,
    results: &enums::PollResults,
) -> Map<String, Value> {
    let results = match results {
        enums::PollResults::PollResults(r) => Some(&**r),
        _ => None,
    };
    let voters: HashMap<&[u8], &types::PollAnswerVoters> = results
        .and_then(|r| r.results.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|v| match v {
            enums::PollAnswerVoters::PollAnswerVoters(v) => Some((v.option.as_slice(), &**v)),
            _ => None,
        })
        .collect();
    let options: Vec<Value> = poll
        .answers
        .iter()
        .enumerate()
        .filter_map(|(i, a)| match a {
            enums::PollAnswer::PollAnswer(a) => Some((i, a)),
            _ => None,
        })
        .map(|(i, a)| {
            let v = voters.get(a.option.as_slice());
            let mut o = Map::new();
            o.insert("index".into(), json!(i));
            o.insert(
                "text".into(),
                json!(sanitize_user_content(Some(text_of(&a.text)), 256, true)),
            );
            o.insert("votes".into(), json!(v.and_then(|v| v.voters)));
            o.insert("chosen".into(), json!(v.is_some_and(|v| v.chosen)));
            if poll.quiz {
                o.insert("correct".into(), json!(v.is_some_and(|v| v.correct)));
            }
            Value::Object(o)
        })
        .collect();
    let mut out = Map::new();
    out.insert("message_id".into(), json!(message_id));
    out.insert(
        "question".into(),
        json!(sanitize_user_content(
            Some(text_of(&poll.question)),
            512,
            true
        )),
    );
    out.insert("closed".into(), json!(poll.closed));
    out.insert("quiz".into(), json!(poll.quiz));
    out.insert("multiple_choice".into(), json!(poll.multiple_choice));
    out.insert("public_voters".into(), json!(poll.public_voters));
    out.insert(
        "total_voters".into(),
        json!(results.and_then(|r| r.total_voters)),
    );
    out.insert("options".into(), Value::Array(options));
    if let Some(solution) = results.and_then(|r| r.solution.as_ref()) {
        out.insert(
            "explanation".into(),
            json!(sanitize_user_content(Some(solution), 512, true)),
        );
    }
    out
}

/// The voters of one option from a `messages.votesList`.
fn voters_of(list: &types::messages::VotesList) -> Vec<Value> {
    let entities = entity_map(&list.users, &list.chats);
    list.votes
        .iter()
        .filter_map(|v| match v {
            enums::MessagePeerVote::MessagePeerVote(v) => Some(&v.peer),
            enums::MessagePeerVote::InputOption(v) => Some(&v.peer),
            enums::MessagePeerVote::Multiple(v) => Some(&v.peer),
            _ => None,
        })
        .filter_map(marked_peer_id)
        .map(|id| {
            let name = entities
                .get(&id)
                .map_or_else(String::new, tg_client::dialogs::display_name);
            json!({"id": id, "name": sanitize_name(&name)})
        })
        .collect()
}

/// Adds the voters of every option to `summary`; the note when Telegram does not show them.
async fn add_voters(
    acc: &Account,
    peer: &enums::InputPeer,
    msg_id: i32,
    poll: &types::Poll,
    limit: i32,
    summary: &mut Map<String, Value>,
) -> Result<Option<&'static str>, ResolveError> {
    let Some(Value::Array(options)) = summary.get_mut("options") else {
        return Ok(None);
    };
    for (option, answer) in options.iter_mut().zip(poll.answers.iter()) {
        let enums::PollAnswer::PollAnswer(answer) = answer else {
            continue;
        };
        let req = functions::messages::GetPollVotes {
            peer: peer.clone(),
            id: msg_id,
            option: Some(answer.option.clone()),
            offset: None,
            limit,
        };
        let list = match acc.client.invoke(&req).await.map_err(ResolveError::from) {
            Ok(enums::messages::VotesList::VotesList(l)) => l,
            Ok(_) => continue,
            Err(e) => {
                return match rpc_message(&e) {
                    Some("POLL_VOTE_REQUIRED") => Ok(Some(
                        "Telegram shows voters only after you vote in this poll.",
                    )),
                    Some("BROADCAST_FORBIDDEN") => {
                        Ok(Some("Telegram does not show who voted in channel polls."))
                    }
                    _ => Err(e),
                };
            }
        };
        if let Value::Object(o) = option {
            o.insert("voters".into(), Value::Array(voters_of(&list)));
        }
    }
    Ok(None)
}

async fn get_poll_results(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_poll_results";
        let message_id = match message_id_arg(args, "message_id") {
            Ok(m) => m,
            Err(reply) => return Ok(reply),
        };
        let voters_limit = args
            .raw("voters_limit")
            .and_then(Value::as_i64)
            .unwrap_or(20);
        if !(0..=MAX_VOTERS).contains(&voters_limit) {
            return Ok(format!(
                "Error: voters_limit must be between 0 and {MAX_VOTERS}."
            ));
        }
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let result = async {
            let message = acc
                .client
                .get_messages_by_id(Some(entity_ref(&entity)), &[message_id])
                .await?
                .into_iter()
                .next()
                .flatten();
            let Some((poll, results)) = message.as_ref().and_then(poll_of) else {
                return Ok(format!(
                    "Error: Message {message_id} in chat {target} is not a poll."
                ));
            };
            let peer = input_of(&entity)?;
            let fresh = acc
                .client
                .invoke(&functions::messages::GetPollResults {
                    peer: peer.clone(),
                    msg_id: message_id,
                    poll_hash: poll.hash,
                })
                .await;
            // Counts the message carries may be old: use them only when the refresh fails,
            // and say so; with none to fall back on, the failure is the answer.
            let (results, stale) = match fresh {
                Ok(u) => (
                    updated_results(&u, poll.id).unwrap_or_else(|| results.clone()),
                    None,
                ),
                Err(e) if has_counts(results) => {
                    tracing::debug!(error = %e, "poll results refresh failed");
                    (results.clone(), Some(e))
                }
                Err(e) => return Err(e.into()),
            };
            let mut summary = poll_summary(message_id, poll, &results);
            if let Some(e) = stale {
                summary.insert("stale".into(), json!(true));
                summary.insert(
                    "results_note".into(),
                    json!(format!(
                        "Telegram did not refresh the counts ({}); these are the counts the \
                         message carried when it was last loaded and may be out of date.",
                        e.rpc()
                            .map_or_else(|| "request failed".to_owned(), |r| r.message.clone())
                    )),
                );
            } else if !has_counts(&results) {
                summary.insert(
                    "results_note".into(),
                    json!(
                        "Telegram sent no vote counts for this poll: it shows them once you \
                         have voted or the poll is closed."
                    ),
                );
            }
            if poll.public_voters && voters_limit > 0 {
                let limit = i32::try_from(voters_limit).unwrap_or(20);
                if let Some(note) =
                    add_voters(&acc, &peer, message_id, poll, limit, &mut summary).await?
                {
                    summary.insert("voters_note".into(), json!(note));
                }
            }
            summary.insert("chat_id".into(), target_value(&target));
            Ok::<_, ResolveError>(tg_core::json::dumps_value(&Value::Object(summary)))
        }
        .await;
        Ok(result.unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// get_message_read_time
// ---------------------------------------------------------------------------------------------

/// The reply for an RPC error of `messages.getOutboxReadDate`, when it has a plain meaning.
fn read_time_reply(message: &str, message_id: i32, chat: &dyn std::fmt::Display) -> Option<String> {
    Some(match message {
        "MESSAGE_NOT_READ_YET" => {
            format!("Message {message_id} in chat {chat} has not been read yet.")
        }
        "YOUR_PRIVACY_RESTRICTED" => "Error: Telegram hides read times from you because you \
             hide your own (Settings > Privacy > Last Seen & Online > Hide Read Time). Turn \
             that off, or use an account with Telegram Premium, to see them."
            .to_owned(),
        "USER_PRIVACY_RESTRICTED" => {
            "Error: The other user's privacy settings hide when they read messages.".to_owned()
        }
        "MESSAGE_TOO_OLD" => "Error: Telegram keeps read times only for messages sent in the \
             last 7 days."
            .to_owned(),
        "MSG_ID_INVALID" | "MESSAGE_ID_INVALID" => {
            format!("Error: Message {message_id} is not one of your sent messages in chat {chat}.")
        }
        "PEER_ID_INVALID" => "Error: Telegram tracks read times only in private chats with \
             users who are not bots; in groups use get_message_read_by."
            .to_owned(),
        _ => return None,
    })
}

async fn get_message_read_time(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_message_read_time";
        let message_id = match message_id_arg(args, "message_id") {
            Ok(m) => m,
            Err(reply) => return Ok(reply),
        };
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        if !matches!(entity, Entity::User(_)) {
            return Ok(read_time_reply("PEER_ID_INVALID", message_id, &target).unwrap_or_default());
        }
        let result = async {
            let answer = acc
                .client
                .invoke(&functions::messages::GetOutboxReadDate {
                    peer: input_of(&entity)?,
                    msg_id: message_id,
                })
                .await?;
            let enums::OutboxReadDate::OutboxReadDate(d) = answer else {
                return Err(ResolveError::NotFound(String::new()));
            };
            Ok::<_, ResolveError>(format!(
                "Message {message_id} in chat {target} was read at {}.",
                isoformat_utc(i64::from(d.date))
            ))
        }
        .await;
        Ok(result.unwrap_or_else(|e| {
            rpc_message(&e)
                .and_then(|m| read_time_reply(m, message_id, &target))
                .unwrap_or_else(|| error_reply(TOOL, &e))
        }))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// get_media_counts
// ---------------------------------------------------------------------------------------------

/// `messages.getSearchCounters` for every filter of [`FILTER_NAMES`].
fn counters_request(
    peer: enums::InputPeer,
    top_msg_id: Option<i32>,
) -> functions::messages::GetSearchCounters {
    functions::messages::GetSearchCounters {
        peer,
        saved_peer_id: None,
        top_msg_id,
        filters: FILTER_NAMES
            .iter()
            .filter_map(|n| messages_filter(n))
            .collect(),
    }
}

/// `{"counts": {name: count}, "approximate": [names]}` of a counters answer.
fn media_counts(counters: &[enums::messages::SearchCounter]) -> Map<String, Value> {
    let mut counts = Map::new();
    let mut approximate = Vec::new();
    for c in counters {
        let enums::messages::SearchCounter::SearchCounter(c) = c else {
            continue;
        };
        let Some(name) = filter_name(&c.filter) else {
            continue;
        };
        counts.insert(name.into(), json!(c.count));
        if c.inexact {
            approximate.push(json!(name));
        }
    }
    let mut out = Map::new();
    out.insert("counts".into(), Value::Object(counts));
    out.insert("approximate".into(), Value::Array(approximate));
    out
}

async fn get_media_counts(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_media_counts";
        let topic = match opt_topic_arg(args) {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let result = async {
            let counters = acc
                .client
                .invoke(&counters_request(input_of(&entity)?, topic))
                .await?;
            let mut out = Map::new();
            out.insert("chat_id".into(), target_value(&target));
            if let Some(t) = topic {
                out.insert("topic_id".into(), json!(t));
            }
            out.extend(media_counts(&counters));
            Ok::<_, ResolveError>(tg_core::json::dumps_value(&Value::Object(out)))
        }
        .await;
        Ok(result.unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// get_message_views
// ---------------------------------------------------------------------------------------------

/// The records of a `messages.getMessagesViews` answer, in request order.
fn views_records(ids: &[i32], answer: &enums::messages::MessageViews) -> Vec<Value> {
    let views: &[enums::MessageViews] = match answer {
        enums::messages::MessageViews::MessageViews(a) => &a.views,
        _ => &[],
    };
    ids.iter()
        .zip(views.iter())
        .map(|(id, v)| {
            let (views, forwards, replies) = match v {
                enums::MessageViews::MessageViews(v) => (
                    v.views,
                    v.forwards,
                    match &v.replies {
                        Some(enums::MessageReplies::MessageReplies(r)) => Some(r.replies),
                        _ => None,
                    },
                ),
                _ => (None, None, None),
            };
            json!({
                "message_id": id,
                "views": views,
                "forwards": forwards,
                "replies": replies,
            })
        })
        .collect()
}

async fn get_message_views(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_message_views";
        let ids = match message_ids_arg(args, "message_ids") {
            Ok(ids) => ids,
            Err(reply) => return Ok(reply),
        };
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let result = async {
            let answer = acc
                .client
                .invoke(&functions::messages::GetMessagesViews {
                    peer: input_of(&entity)?,
                    id: ids.clone(),
                    increment: false,
                })
                .await?;
            let mut meta = Map::new();
            meta.insert("chat_id".into(), target_value(&target));
            Ok::<_, ResolveError>(format_tool_result(views_records(&ids, &answer), Some(meta)))
        }
        .await;
        Ok(result.unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn args(v: &Value) -> Args {
        Args::from_validated(v.as_object().cloned().unwrap_or_default())
    }

    fn text(t: &str) -> enums::TextWithEntities {
        enums::TextWithEntities::TextWithEntities(Box::new(types::TextWithEntities {
            text: t.into(),
            entities: Vec::new(),
        }))
    }

    #[test]
    fn argument_checks() {
        assert_eq!(limit_arg(&args(&json!({})), 50), Ok(50));
        assert_eq!(limit_arg(&args(&json!({"limit": 100})), 50), Ok(100));
        assert!(limit_arg(&args(&json!({"limit": 0})), 50).is_err());
        assert!(limit_arg(&args(&json!({"limit": 101})), 50).is_err());
        assert_eq!(
            message_id_arg(&args(&json!({"message_id": 5})), "message_id"),
            Ok(5)
        );
        assert!(message_id_arg(&args(&json!({"message_id": 0})), "message_id").is_err());
        assert!(message_id_arg(&args(&json!({"message_id": 1_i64 << 40})), "message_id").is_err());
        assert_eq!(
            message_ids_arg(&args(&json!({"message_ids": [3, 4]})), "message_ids"),
            Ok(vec![3, 4])
        );
        assert!(message_ids_arg(&args(&json!({"message_ids": []})), "message_ids").is_err());
        assert!(message_ids_arg(&args(&json!({"message_ids": [1, -2]})), "message_ids").is_err());
        assert!(message_ids_arg(&args(&json!({})), "message_ids").is_err());
        assert_eq!(opt_topic_arg(&args(&json!({}))), Ok(None));
        assert_eq!(opt_topic_arg(&args(&json!({"topic_id": 9}))), Ok(Some(9)));
        assert!(opt_topic_arg(&args(&json!({"topic_id": 0}))).is_err());
    }

    #[test]
    fn translation_sources() {
        assert_eq!(
            translate_source(false, None, Some("hola")),
            Ok(TranslateSource::Text("hola".into()))
        );
        assert_eq!(
            translate_source(true, Some(&json!([1, 2])), None),
            Ok(TranslateSource::Messages(vec![1, 2]))
        );
        let usage = Err("Error: Pass either chat_id with message_ids, or text.".to_owned());
        assert_eq!(translate_source(false, None, None), usage);
        assert_eq!(translate_source(false, None, Some("  ")), usage);
        assert_eq!(translate_source(true, None, None), usage);
        assert_eq!(translate_source(true, Some(&json!([1])), Some("x")), usage);
        assert_eq!(translate_source(false, Some(&json!([1])), None), usage);
        assert!(translate_source(true, Some(&json!([])), None).is_err());
        assert_eq!(lang_arg(" EN "), Ok("en".into()));
        assert_eq!(lang_arg("pt-br"), Ok("pt-br".into()));
        assert!(lang_arg("e").is_err());
        assert!(lang_arg("english language").is_err());
    }

    #[test]
    fn translation_requests() {
        let peer = enums::InputPeer::InputPeerSelf;
        let req = translate_request(
            Some(peer.clone()),
            &TranslateSource::Messages(vec![7]),
            "de",
        );
        assert_eq!(req.peer, Some(peer.clone()));
        assert_eq!(req.id, Some(vec![7]));
        assert!(req.text.is_none());
        assert_eq!(req.to_lang, "de");
        let req = translate_request(Some(peer), &TranslateSource::Text("hi".into()), "fr");
        assert!(req.peer.is_none() && req.id.is_none());
        assert_eq!(req.text, Some(vec![text("hi")]));

        let answer = enums::messages::TranslatedText::TranslateResult(Box::new(
            types::messages::TranslateResult {
                result: vec![text("Hallo"), text("Welt")],
            },
        ));
        assert_eq!(
            translation_result(&TranslateSource::Messages(vec![1, 2]), "de", &answer),
            r#"{"to_lang": "de", "translations": [{"message_id": 1, "text": "Hallo"}, {"message_id": 2, "text": "Welt"}]}"#
        );
        assert_eq!(
            translation_result(&TranslateSource::Text("x".into()), "de", &answer),
            r#"{"to_lang": "de", "text": "Hallo"}"#
        );
    }

    #[test]
    fn unread_requests() {
        let req = unread_mentions_request(enums::InputPeer::InputPeerSelf, Some(4), 30);
        assert_eq!((req.top_msg_id, req.limit, req.offset_id), (Some(4), 30, 0));
        let req = unread_reactions_request(enums::InputPeer::InputPeerSelf, None, 10);
        assert_eq!(
            (req.top_msg_id, req.limit, req.saved_peer_id),
            (None, 10, None)
        );
        assert_eq!(Unread::Mentions.tool(), "get_unread_mentions");
        assert_eq!(Unread::Reactions.noun(), "reactions");
    }

    fn poll(quiz: bool) -> types::Poll {
        let answer = |t: &str, b: u8| {
            enums::PollAnswer::PollAnswer(Box::new(types::PollAnswer {
                text: text(t),
                option: vec![b],
                media: None,
                added_by: None,
                date: None,
            }))
        };
        types::Poll {
            id: 77,
            closed: false,
            public_voters: true,
            multiple_choice: false,
            quiz,
            open_answers: false,
            revoting_disabled: false,
            shuffle_answers: false,
            hide_results_until_close: false,
            creator: false,
            subscribers_only: false,
            question: text("Best?"),
            answers: vec![answer("A", 0), answer("B", 1)],
            close_period: None,
            close_date: None,
            countries_iso2: None,
            hash: 5,
        }
    }

    fn results() -> enums::PollResults {
        let v = |b: u8, n: i32, chosen: bool, correct: bool| {
            enums::PollAnswerVoters::PollAnswerVoters(Box::new(types::PollAnswerVoters {
                chosen,
                correct,
                option: vec![b],
                voters: Some(n),
                recent_voters: None,
            }))
        };
        enums::PollResults::PollResults(Box::new(types::PollResults {
            min: false,
            has_unread_votes: false,
            can_view_stats: false,
            results: Some(vec![v(1, 3, true, true), v(0, 1, false, false)]),
            total_voters: Some(4),
            recent_voters: None,
            solution: Some("Because".into()),
            solution_entities: None,
            solution_media: None,
        }))
    }

    #[test]
    fn poll_summaries() {
        let s = poll_summary(9, &poll(true), &results());
        assert_eq!(
            Value::Object(s),
            json!({
                "message_id": 9,
                "question": "Best?",
                "closed": false,
                "quiz": true,
                "multiple_choice": false,
                "public_voters": true,
                "total_voters": 4,
                "options": [
                    {"index": 0, "text": "A", "votes": 1, "chosen": false, "correct": false},
                    {"index": 1, "text": "B", "votes": 3, "chosen": true, "correct": true},
                ],
                "explanation": "Because",
            })
        );
        let s = poll_summary(9, &poll(false), &results());
        assert!(s["options"][0].get("correct").is_none());

        let update = enums::Updates::UpdateShort(Box::new(types::UpdateShort {
            update: enums::Update::MessagePoll(Box::new(types::UpdateMessagePoll {
                peer: None,
                msg_id: None,
                top_msg_id: None,
                poll_id: 77,
                poll: None,
                results: results(),
            })),
            date: 0,
        }));
        assert!(updated_results(&update, 77).is_some());
        assert!(updated_results(&update, 78).is_none());
    }

    #[test]
    fn poll_voters() {
        let list = types::messages::VotesList {
            count: 1,
            votes: vec![enums::MessagePeerVote::MessagePeerVote(Box::new(
                types::MessagePeerVote {
                    peer: enums::Peer::User(Box::new(types::PeerUser { user_id: 42 })),
                    option: vec![0],
                    date: 0,
                },
            ))],
            chats: Vec::new(),
            users: Vec::new(),
            next_offset: None,
        };
        assert_eq!(voters_of(&list), vec![json!({"id": 42, "name": "[empty]"})]);
    }

    #[test]
    fn read_time_errors() {
        assert_eq!(
            read_time_reply("MESSAGE_NOT_READ_YET", 5, &"@bob").as_deref(),
            Some("Message 5 in chat @bob has not been read yet.")
        );
        for code in [
            "YOUR_PRIVACY_RESTRICTED",
            "USER_PRIVACY_RESTRICTED",
            "MESSAGE_TOO_OLD",
            "MSG_ID_INVALID",
            "PEER_ID_INVALID",
        ] {
            assert!(
                read_time_reply(code, 5, &"@bob")
                    .unwrap()
                    .starts_with("Error: ")
            );
        }
        assert!(read_time_reply("FLOOD_WAIT_3", 5, &"@bob").is_none());
    }

    #[test]
    fn counters() {
        let req = counters_request(enums::InputPeer::InputPeerSelf, Some(3));
        assert_eq!(req.filters.len(), FILTER_NAMES.len());
        assert_eq!(req.top_msg_id, Some(3));
        let c = |f: enums::MessagesFilter, count: i32, inexact: bool| {
            enums::messages::SearchCounter::SearchCounter(Box::new(
                types::messages::SearchCounter {
                    inexact,
                    filter: f,
                    count,
                },
            ))
        };
        let out = media_counts(&[
            c(enums::MessagesFilter::InputMessagesFilterPhotos, 12, false),
            c(enums::MessagesFilter::InputMessagesFilterUrl, 300, true),
            c(enums::MessagesFilter::InputMessagesFilterPinned, 1, false),
        ]);
        assert_eq!(
            Value::Object(out),
            json!({"counts": {"photos": 12, "links": 300}, "approximate": ["links"]})
        );
    }

    #[test]
    fn views() {
        let answer =
            enums::messages::MessageViews::MessageViews(Box::new(types::messages::MessageViews {
                views: vec![
                    enums::MessageViews::MessageViews(Box::new(types::MessageViews {
                        views: Some(10),
                        forwards: Some(2),
                        replies: None,
                    })),
                    enums::MessageViews::MessageViews(Box::new(types::MessageViews {
                        views: None,
                        forwards: None,
                        replies: None,
                    })),
                ],
                chats: Vec::new(),
                users: Vec::new(),
            }));
        assert_eq!(
            views_records(&[5, 6], &answer),
            vec![
                json!({"message_id": 5, "views": 10, "forwards": 2, "replies": null}),
                json!({"message_id": 6, "views": null, "forwards": null, "replies": null}),
            ]
        );
    }
}
