//! Read tools: `get_messages`, `list_messages`, `get_message_context` and
//! `get_scheduled_messages`.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::{Map, Value, json};
use tg_client::{Entity, IterParams, Message, PeerRef, ResolveError};
use tg_core::policy::PolicyAction;
use tg_core::sanitize::{format_tool_result, sanitize_user_content};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions};

use super::common::{chat_arg, opt_peer_arg, raw_arg};
use super::filters::{self, DayEnd};
use super::render::{
    self, Topics, collect_allowed_topics, custom_emoji_metadata, dumps, effective_read_topics,
    format_message_line, in_allowed_topics, is_forum, keep_allowed_topics, links_line_part,
    message_reply_id, message_to_dict_with, topic_refusal, topic_thread, topics_for_messages,
};
use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, with_account,
};
use crate::runtime::Account;

/// Registers the tools of this file.
pub(super) fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_messages", get_messages)?;
    reg.register("list_messages", list_messages)?;
    reg.register("get_message_context", get_message_context)?;
    reg.register("get_scheduled_messages", get_scheduled_messages)?;
    Ok(())
}

/// The peer reference of a resolved entity.
pub(crate) fn entity_ref(entity: &Entity) -> PeerRef<'static> {
    match entity.peer() {
        Some((kind, id)) => PeerRef::Peer(kind, id),
        None => PeerRef::Id(0),
    }
}

/// The forum topics the policy allows for this chat (`None` when all are allowed).
pub(crate) fn allowed_topics(app: &App, target: &Target, entity: &Entity) -> Topics {
    app.policy
        .allowed_topics(Some(target.ident()), Some(&core_entity(entity)))
}

/// The in-body allowlist / blocklist check of the read tools (`privacy_refusal` text).
pub(crate) fn read_refusal(
    app: &App,
    tool: &str,
    target: &Target,
    entity: &Entity,
) -> Option<String> {
    if !app.policy.has_chat_policy() {
        return None;
    }
    let core = core_entity(entity);
    if app
        .policy
        .is_allowed(Some(target.ident()), Some(&core), PolicyAction::Read)
    {
        return None;
    }
    let err = app
        .policy
        .check_access(Some(target.ident()), Some(&core), PolicyAction::Read);
    Some(tg_core::errors::privacy_refusal(tool, err.as_deref()))
}

/// The JSON value of a chat argument after validation (an int, or the string as given).
pub(crate) fn target_value(target: &Target) -> Value {
    match target {
        Target::Id(id) | Target::Alias { id, .. } => json!(id),
        Target::Handle(h) => json!(h),
    }
}

/// A list of ids as `[1, 2]`.
fn int_list(ids: &[i64]) -> String {
    let parts: Vec<String> = ids.iter().map(ToString::to_string).collect();
    format!("[{}]", parts.join(", "))
}

fn int_arg(args: &Args, name: &str, default: i64) -> i64 {
    args.raw(name).and_then(Value::as_i64).unwrap_or(default)
}

fn generic_error(tool: &str) -> String {
    error_reply(tool, &ResolveError::NotFound(String::new()))
}

// ---------------------------------------------------------------------------------------------
// get_messages
// ---------------------------------------------------------------------------------------------

async fn get_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_messages";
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
        Ok(get_messages_body(app, &acc, args, &target)
            .await
            .unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

async fn get_messages_body(
    app: &App,
    acc: &Account,
    args: &Args,
    target: &Target,
) -> Result<String, ResolveError> {
    const TOOL: &str = "get_messages";
    let cl = &acc.client;
    let entity = resolve_entity(acc, target).await?;
    if let Some(refusal) = read_refusal(app, TOOL, target, &entity) {
        return Ok(refusal);
    }
    let page = int_arg(args, "page", 1);
    let page_size = int_arg(args, "page_size", 20);
    let offset = page.saturating_sub(1).saturating_mul(page_size);
    let allowed = allowed_topics(app, target, &entity);
    let effective = match effective_read_topics(TOOL, target, &raw_arg(args, "topic_id"), allowed) {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let offset_date =
        match filters::opt_date(str_arg(args, "offset_date"), "offset_date", DayEnd::End) {
            Ok(d) => d,
            Err(reply) => return Ok(reply),
        };
    let wanted: Vec<i64> = args
        .raw("message_ids")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_i64).collect());
    let mut missing: Vec<i64> = Vec::new();
    let messages = if wanted.is_empty() {
        let params = IterParams {
            limit: Some(page_size),
            add_offset: i32::try_from(offset).unwrap_or(i32::MAX),
            reply_to: topic_thread(&entity, &effective),
            offset_date,
            ..IterParams::default()
        };
        let msgs = cl
            .iter_messages(Some(entity_ref(&entity)), params)
            .await?
            .collect()
            .await?;
        keep_allowed_topics(msgs, &effective)
    } else {
        let Ok(ids) = wanted
            .iter()
            .map(|&i| i32::try_from(i))
            .collect::<Result<Vec<i32>, _>>()
        else {
            return Ok(generic_error(TOOL));
        };
        let fetched: Vec<Message> = cl
            .get_messages_by_id(Some(entity_ref(&entity)), &ids)
            .await?
            .into_iter()
            .flatten()
            .collect();
        let allowed = keep_allowed_topics(fetched, &effective);
        let mut by_id: HashMap<i64, Message> = HashMap::new();
        for m in allowed {
            by_id.insert(i64::from(m.id()), m);
        }
        missing = wanted
            .iter()
            .copied()
            .filter(|id| !by_id.contains_key(id))
            .collect();
        wanted
            .iter()
            .filter_map(|id| by_id.get(id).cloned())
            .collect()
    };
    if messages.is_empty() {
        if !missing.is_empty() {
            return Ok(format!("Error: Not found: {}", int_list(&missing)));
        }
        return Ok("No messages found for this page.".into());
    }
    let chat_id = entity.marked_id();
    super::prefetch::prefetch_transcripts(acc, &entity, chat_id, &messages).await;
    let forum = is_forum(&entity);
    let mut lines: Vec<String> = messages
        .iter()
        .map(|m| format_message_line(m, chat_id, forum))
        .collect();
    let topics = topics_for_messages(cl, &entity, &messages).await;
    if !topics.is_empty() {
        lines.push(format!("Topics: {}", dumps(&Value::Object(topics))));
    }
    if !missing.is_empty() {
        lines.push(format!("Not found: {}", int_list(&missing)));
    }
    Ok(lines.join("\n"))
}

// ---------------------------------------------------------------------------------------------
// list_messages
// ---------------------------------------------------------------------------------------------

/// The error for a day argument that is not `YYYY-MM-DD`.
pub(crate) fn day_format_error(name: &str) -> String {
    format!("Error: Invalid {name} format. Use YYYY-MM-DD.")
}

/// Days in a month of the proleptic Gregorian calendar.
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Parses a `YYYY-MM-DD` day as the Unix time of that UTC midnight.
/// `%Y` takes four digits, `%m` and `%d` one or two (`%d` also a space and one digit).
pub(crate) fn parse_utc_day(value: &str) -> Option<i64> {
    let mut parts = value.splitn(3, '-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if y.len() != 4 || !digits(y) {
        return None;
    }
    if m.is_empty() || m.len() > 2 || !digits(m) {
        return None;
    }
    let d = match d.strip_prefix(' ') {
        Some(rest) if rest.len() == 1 && digits(rest) && rest != "0" => rest,
        None if !d.is_empty() && d.len() <= 2 && digits(d) => d,
        _ => return None,
    };
    let (year, month, day): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    if year < 1 || !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400)
}

async fn list_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "list_messages";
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
        let filter = match filters::filter_arg(str_arg(args, "filter")) {
            Ok(f) => f,
            Err(reply) => return Ok(reply),
        };
        let sender = match opt_peer_arg(
            app,
            &acc,
            TOOL,
            "from_user",
            &raw_arg(args, "from_user"),
            PolicyAction::Read,
        )
        .await
        {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        };
        let narrow = Narrow {
            filter,
            sender: sender.as_ref().map(entity_ref),
        };
        Ok(list_messages_body(app, &acc, args, &target, narrow)
            .await
            .unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

fn str_arg<'a>(args: &'a Args, name: &str) -> Option<&'a str> {
    args.raw(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The search-only narrowing of `list_messages`: a media filter and a sender.
struct Narrow {
    filter: Option<enums::MessagesFilter>,
    sender: Option<PeerRef<'static>>,
}

impl Narrow {
    /// Whether the listing needs `messages.search`.
    const fn is_search(&self) -> bool {
        self.filter.is_some() || self.sender.is_some()
    }
}

#[allow(clippy::too_many_lines)]
async fn list_messages_body(
    app: &App,
    acc: &Account,
    args: &Args,
    target: &Target,
    narrow: Narrow,
) -> Result<String, ResolveError> {
    const TOOL: &str = "list_messages";
    let cl = &acc.client;
    let entity = resolve_entity(acc, target).await?;
    let mut from_ts = None;
    let mut to_end = None;
    if let Some(v) = str_arg(args, "from_date") {
        match parse_utc_day(v) {
            Some(t) => from_ts = Some(t),
            None => return Ok(day_format_error("from_date")),
        }
    }
    if let Some(v) = str_arg(args, "to_date") {
        match parse_utc_day(v) {
            // Next midnight: the bound covers the whole day.
            Some(t) => to_end = Some(t + 86_400),
            None => return Ok(day_format_error("to_date")),
        }
    }
    let limit = int_arg(args, "limit", 20);
    let want = usize::try_from(limit).unwrap_or(0);
    let allowed = allowed_topics(app, target, &entity);
    let effective = match effective_read_topics(TOOL, target, &raw_arg(args, "topic_id"), allowed) {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let thread = topic_thread(&entity, &effective);
    let peer = entity_ref(&entity);
    let to_i32 = |t: i64| i32::try_from(t).ok();
    let full = |found: &Vec<Message>| found.len() >= want.max(1);
    let query = str_arg(args, "search_query");
    let messages: Vec<Message> = if query.is_some() || narrow.is_search() {
        let params = IterParams {
            search: query,
            filter: narrow.filter,
            from_user: narrow.sender,
            offset_date: to_end.and_then(to_i32),
            min_date: from_ts.and_then(to_i32),
            top_msg_id: thread,
            ..IterParams::default()
        };
        let mut it = cl.iter_messages(Some(peer), params).await?;
        let mut found = Vec::new();
        while let Some(m) = it.next().await? {
            let date = i64::from(m.date());
            if to_end.is_some_and(|end| date >= end) {
                continue;
            }
            if from_ts.is_some_and(|from| date < from) {
                break;
            }
            if !in_allowed_topics(&m, &effective) {
                continue;
            }
            found.push(m);
            if full(&found) {
                break;
            }
        }
        found
    } else if let Some(from) = from_ts {
        let params = IterParams {
            offset_date: to_i32(from),
            reverse: true,
            reply_to: thread,
            ..IterParams::default()
        };
        let mut it = cl.iter_messages(Some(peer), params).await?;
        let mut found = Vec::new();
        while let Some(m) = it.next().await? {
            let date = i64::from(m.date());
            if to_end.is_some_and(|end| date >= end) {
                break;
            }
            if date < from {
                continue;
            }
            if !in_allowed_topics(&m, &effective) {
                continue;
            }
            found.push(m);
            if full(&found) {
                break;
            }
        }
        found
    } else if let Some(end) = to_end {
        let params = IterParams {
            offset_date: to_i32(end),
            reply_to: thread,
            ..IterParams::default()
        };
        let mut it = cl.iter_messages(Some(peer), params).await?;
        collect_allowed_topics(&mut it, &effective, want).await?
    } else {
        let params = IterParams {
            limit: Some(limit),
            reply_to: thread,
            ..IterParams::default()
        };
        let msgs = cl
            .iter_messages(Some(peer), params)
            .await?
            .collect()
            .await?;
        keep_allowed_topics(msgs, &effective)
    };
    if messages.is_empty() {
        return Ok("No messages found matching the criteria.".into());
    }
    let chat_id = entity.marked_id();
    super::prefetch::prefetch_transcripts(acc, &entity, chat_id, &messages).await;
    let forum = is_forum(&entity);
    let fwd = render::forward_entities(cl, &messages).await;
    let records: Vec<Value> = messages
        .iter()
        .map(|m| Value::Object(message_to_dict_with(m, chat_id, forum, &fwd)))
        .collect();
    let topics = topics_for_messages(cl, &entity, &messages).await;
    let metadata = (!topics.is_empty()).then(|| {
        let mut meta = Map::new();
        meta.insert("topics".into(), Value::Object(topics));
        meta
    });
    Ok(format_tool_result(records, metadata))
}

// ---------------------------------------------------------------------------------------------
// get_message_context
// ---------------------------------------------------------------------------------------------

async fn get_message_context(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_message_context";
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
        Ok(context_body(app, &acc, args, &target)
            .await
            .unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

async fn one_message(
    acc: &Account,
    entity: &Entity,
    id: i32,
) -> Result<Option<Message>, ResolveError> {
    Ok(acc
        .client
        .get_messages_by_id(Some(entity_ref(entity)), &[id])
        .await?
        .into_iter()
        .next()
        .flatten())
}

async fn context_body(
    app: &App,
    acc: &Account,
    args: &Args,
    target: &Target,
) -> Result<String, ResolveError> {
    const TOOL: &str = "get_message_context";
    let cl = &acc.client;
    let message_id = int_arg(args, "message_id", 0);
    let context_size = int_arg(args, "context_size", 3);
    let chat = resolve_entity(acc, target).await?;
    let allowed = allowed_topics(app, target, &chat);
    let thread = topic_thread(&chat, &allowed);
    let Ok(mid) = i32::try_from(message_id) else {
        return Ok(generic_error(TOOL));
    };
    let before = cl
        .iter_messages(
            Some(entity_ref(&chat)),
            IterParams {
                limit: Some(context_size),
                max_id: mid,
                reply_to: thread,
                ..IterParams::default()
            },
        )
        .await?
        .collect()
        .await?;
    let central = one_message(acc, &chat, mid).await?;
    let after = cl
        .iter_messages(
            Some(entity_ref(&chat)),
            IterParams {
                limit: Some(context_size),
                min_id: mid,
                reverse: true,
                reply_to: thread,
                ..IterParams::default()
            },
        )
        .await?
        .collect()
        .await?;
    let Some(central) = central else {
        return Ok(format!(
            "Error: Message with ID {message_id} not found in chat {target}."
        ));
    };
    if !in_allowed_topics(&central, &allowed) {
        let topics = allowed.clone().unwrap_or_default();
        return Ok(topic_refusal(
            TOOL,
            target,
            &topics,
            &format!("Message {message_id}"),
        ));
    }
    let mut all: Vec<Message> = before;
    all.push(central);
    all.extend(after);
    let mut all = keep_allowed_topics(all, &allowed);
    all.sort_by_key(Message::id);
    let chat_id = chat.marked_id();
    let forum = is_forum(&chat);
    let fwd = render::forward_entities(cl, &all).await;
    let mut records = Vec::with_capacity(all.len());
    for m in &all {
        let mut record = message_to_dict_with(m, chat_id, forum, &fwd);
        record.insert("is_target".into(), json!(i64::from(m.id()) == message_id));
        if let Some(replied) = message_reply_id(m) {
            let same_chat = reply_peer(m).is_none_or(|p| Some(p) == chat_id);
            if same_chat {
                match one_message(acc, &chat, replied).await {
                    Ok(Some(r)) if in_allowed_topics(&r, &allowed) => {
                        let rfwd = render::forward_entities(cl, std::slice::from_ref(&r)).await;
                        record.insert(
                            "replied_message".into(),
                            Value::Object(message_to_dict_with(&r, chat_id, forum, &rfwd)),
                        );
                    }
                    Ok(_) => {}
                    Err(_) => {
                        record.insert("replied_message".into(), Value::Null);
                    }
                }
            }
        }
        records.push(Value::Object(record));
    }
    let mut metadata = Map::new();
    metadata.insert("chat_id".into(), target_value(target));
    metadata.insert("target_message_id".into(), json!(message_id));
    let topics = topics_for_messages(cl, &chat, &all).await;
    if !topics.is_empty() {
        metadata.insert("topics".into(), Value::Object(topics));
    }
    Ok(format_tool_result(records, Some(metadata)))
}

/// Marked id of `reply_to.reply_to_peer_id`, when the header names another peer.
fn reply_peer(m: &Message) -> Option<i64> {
    let h = match &m.raw {
        enums::Message::Message(x) => x.reply_to.as_ref(),
        enums::Message::Service(x) => x.reply_to.as_ref(),
        _ => None,
    }?;
    match h {
        enums::MessageReplyHeader::MessageReplyHeader(h) => h
            .reply_to_peer_id
            .as_ref()
            .and_then(tg_client::messages::marked_peer_id),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// get_scheduled_messages
// ---------------------------------------------------------------------------------------------

async fn get_scheduled_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_scheduled_messages";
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
        Ok(scheduled_body(&acc, &target)
            .await
            .unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

async fn scheduled_body(acc: &Account, target: &Target) -> Result<String, ResolveError> {
    let entity = resolve_entity(acc, target).await?;
    let Some(peer) = entity.input_peer() else {
        return Err(ResolveError::NotFound(String::new()));
    };
    let result = acc
        .client
        .invoke(&functions::messages::GetScheduledHistory { peer, hash: 0 })
        .await
        .map_err(ResolveError::from)?;
    let raws = match result {
        enums::messages::Messages::Messages(m) => m.messages,
        enums::messages::Messages::Slice(m) => m.messages,
        enums::messages::Messages::ChannelMessages(m) => m.messages,
        _ => Vec::new(),
    };
    if raws.is_empty() {
        return Ok(format!("No scheduled messages in chat {target}."));
    }
    let mut out = vec![format!(
        "Scheduled messages in chat {target} ({}):",
        raws.len()
    )];
    for raw in raws {
        let msg = Message::new(raw, &HashMap::new(), None);
        let preview = sanitize_user_content(Some(msg.text()), 100, false).replace('\n', "\\n");
        let date = if msg.is_empty() {
            "unknown".to_owned()
        } else {
            tg_core::time::isoformat_utc(i64::from(msg.date()))
        };
        let mut line = format!("ID: {} | Scheduled: {date} | Text: {preview}", msg.id());
        let emojis = custom_emoji_metadata(&msg);
        if !emojis.is_empty() {
            let _ = write!(line, " | custom_emojis: {}", dumps(&Value::Array(emojis)));
        }
        let links = links_line_part(&msg);
        if !links.is_empty() {
            let _ = write!(line, " | {links}");
        }
        out.push(line);
    }
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days() {
        assert_eq!(parse_utc_day("1970-01-01"), Some(0));
        assert_eq!(parse_utc_day("2024-05-06"), Some(1_714_953_600));
        assert_eq!(parse_utc_day("2024-5-6"), Some(1_714_953_600));
        assert_eq!(parse_utc_day("2024-05- 6"), Some(1_714_953_600));
        assert_eq!(parse_utc_day("2024-02-30"), None);
        assert_eq!(parse_utc_day("2024-02-29"), Some(1_709_164_800));
        assert_eq!(parse_utc_day("24-02-01"), None);
        assert_eq!(parse_utc_day("2024-02-01 "), None);
        assert_eq!(parse_utc_day("2024/02/01"), None);
        assert_eq!(int_list(&[1, 2]), "[1, 2]");
        assert_eq!(int_list(&[]), "[]");
    }
}
