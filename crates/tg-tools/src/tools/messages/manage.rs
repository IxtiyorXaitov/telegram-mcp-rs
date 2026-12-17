//! Forwarding, deleting, pinning and the typing indicator: `delete_scheduled_message`,
//! `forward_message`, `forward_messages`, `delete_message`, `delete_chat_history`,
//! `delete_messages_bulk`, `pin_message`, `unpin_message`, `unpin_all_messages`, `send_typing`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value};
use tg_client::{CallOpts, Entity, Message, PeerRef, ResolveError};
use tg_core::audit::{AuditEvent, AuditLog, audit_log_path};
use tg_core::errors::{CodePrefix, Failure, format_error, privacy_refusal};
use tg_core::policy::PolicyAction;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::common::{chat_arg, raw_arg};
use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, with_account,
};
use crate::runtime::Account;

/// Telegram accepts at most 100 message IDs in one forward request.
pub(crate) const FORWARD_MESSAGES_CHUNK: usize = 100;
/// Message IDs per delete request.
pub(crate) const DELETE_MESSAGES_CHUNK: usize = 100;

/// Telegram drops a typing indicator after about 5 s, so it is refreshed this often.
const TYPING_REFRESH_SECONDS: f64 = 4.0;
/// Longest typing call.
const TYPING_MAX_SECONDS: f64 = 45.0;
/// Bound on the whole typing loop.
const TYPING_OPERATION_TIMEOUT: Duration = Duration::from_secs(50);
/// Bound on the request that clears the indicator.
const TYPING_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

const FORWARD_BLOCKED: &str = "Forwarding from this chat is blocked by TELEGRAM_BLOCKED_CHAT_IDS.";
const TOPIC_ID_ERROR: &str = "Error: topic_id must be a positive integer.";

/// Registers the tools of this file.
pub(super) fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("delete_scheduled_message", delete_scheduled_message)?;
    reg.register("forward_message", forward_message)?;
    reg.register("forward_messages", forward_messages)?;
    reg.register("delete_message", delete_message)?;
    reg.register("delete_chat_history", delete_chat_history)?;
    reg.register("delete_messages_bulk", delete_messages_bulk)?;
    reg.register("pin_message", pin_message)?;
    reg.register("unpin_message", unpin_message)?;
    reg.register("unpin_all_messages", unpin_all_messages)?;
    reg.register("send_typing", send_typing)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// A failure inside a tool body: a formatted reply, or an exception escaping as a tool error.
enum Fail {
    /// A tool error with this text.
    Tool(String),
    /// A client error, formatted by [`error_reply`](crate::app::error_reply).
    Client(ResolveError),
    /// Any other failure (`An error occurred (code: X).`); the text is its class name.
    Other(&'static str),
}

impl From<ResolveError> for Fail {
    fn from(e: ResolveError) -> Self {
        Self::Client(e)
    }
}

impl From<tg_client::Error> for Fail {
    fn from(e: tg_client::Error) -> Self {
        Self::Client(ResolveError::Rpc(e))
    }
}

impl Fail {
    /// The reply text, or the tool error.
    fn reply(&self, tool: &str) -> Result<String, ToolError> {
        match self {
            Self::Tool(text) => Err(ToolError::Failed(text.clone())),
            Self::Client(e) => Ok(error_reply(tool, e)),
            Self::Other(_) => Ok(other_error(tool)),
        }
    }

    /// The error class name reported in audit outcomes.
    fn class_name(&self) -> String {
        match self {
            Self::Tool(_) => "ToolError".into(),
            Self::Client(e) => exception_class(e),
            Self::Other(name) => (*name).into(),
        }
    }

    /// The RPC error class, if this is an RPC error.
    fn rpc_class(&self) -> Option<&'static str> {
        match self {
            Self::Client(ResolveError::Rpc(tg_client::Error::Rpc(r))) => {
                Some(tl_api::errors::classify(r.code, &r.message).class_name)
            }
            _ => None,
        }
    }
}

/// The generic error reply for a failure that is neither an RPC error nor a known kind.
fn other_error(tool: &str) -> String {
    format_error(tool, &Failure::Other, CodePrefix::Auto, None, |_, _| {
        String::new()
    })
    .text
}

/// The error class name of a client error (for audit outcomes).
pub(crate) fn exception_class(e: &ResolveError) -> String {
    match e {
        ResolveError::Rpc(tg_client::Error::Rpc(r)) => tl_api::errors::classify(r.code, &r.message)
            .class_name
            .to_owned(),
        ResolveError::Rpc(tg_client::Error::Decode(_)) => "TypeNotFoundError".into(),
        ResolveError::Rpc(tg_client::Error::BadMessage { .. }) => "BadMessageError".into(),
        ResolveError::Rpc(tg_client::Error::Connect(_) | tg_client::Error::Closed(_)) => {
            "ConnectionError".into()
        }
        ResolveError::NotFound(_) | ResolveError::Rpc(_) => "ValueError".into(),
        ResolveError::Denied(_) => "ChatAccessDeniedError".into(),
        ResolveError::AskUser(_) => "AliasNeedsUser".into(),
    }
}

/// A list of ids as `[1, 2]`.
pub(crate) fn list_str(ids: &[i64]) -> String {
    let parts: Vec<String> = ids.iter().map(ToString::to_string).collect();
    format!("[{}]", parts.join(", "))
}

/// The ids as a list, or `not returned by Telegram` when there are none.
fn ids_or_not_returned(ids: &[i64]) -> String {
    if ids.is_empty() {
        "not returned by Telegram".into()
    } else {
        list_str(ids)
    }
}

/// A message id as the TL `int` it is sent as; ids out of range are the generic error.
fn tl_id(id: i64) -> Result<i32, Fail> {
    i32::try_from(id).map_err(|_| Fail::Other("error"))
}

fn tl_ids(ids: &[i64]) -> Result<Vec<i32>, Fail> {
    ids.iter().map(|&id| tl_id(id)).collect()
}

/// The exact peer of a resolved entity.
fn peer_of(e: &Entity) -> PeerRef<'static> {
    e.peer()
        .map_or(PeerRef::Id(0), |(kind, id)| PeerRef::Peer(kind, id))
}

/// The input peer of an entity.
fn input_of(e: &Entity) -> Result<enums::InputPeer, Fail> {
    e.input_peer().ok_or_else(|| {
        Fail::Client(ResolveError::NotFound(
            "Cannot cast Chat to any kind of InputPeer.".into(),
        ))
    })
}

fn is_channel(e: &Entity) -> bool {
    matches!(e, Entity::Chat(enums::Chat::Channel(_)))
}

/// The chat argument as given (int, or the string as written).
fn target_value(t: &Target) -> Value {
    match t {
        Target::Id(id) | Target::Alias { id, .. } => Value::from(*id),
        Target::Handle(h) => Value::from(h.as_str()),
    }
}

/// `record_audit_event`.
fn record_audit(
    tool: &str,
    chat: &Target,
    outcome: &str,
    account: Option<&str>,
    message_ids: Option<Vec<i64>>,
    revoke: Option<bool>,
    extra: Option<Map<String, Value>>,
) {
    // One log for the process, so a write failure is reported once.
    static LOG: std::sync::OnceLock<AuditLog> = std::sync::OnceLock::new();
    let log = LOG.get_or_init(|| {
        let get = |k: &str| std::env::var(k).ok();
        // The per-user state folder; the working directory only when there is no home at all.
        let default_dir = tg_core::userdirs::state_dir(get)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        AuditLog::new(audit_log_path(
            get("TELEGRAM_AUDIT_LOG").as_deref(),
            &default_dir,
        ))
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let now = tg_core::time::DateTime::utc(
        i64::try_from(now.as_secs()).unwrap_or(0),
        now.subsec_micros(),
    );
    log.record(
        &AuditEvent {
            tool,
            chat_id: target_value(chat),
            outcome,
            account,
            message_ids,
            revoke,
            extra,
        },
        now,
    );
}

/// A random 64-bit request id (`random_id`).
fn random_id() -> i64 {
    tg_client::random_id()
}

/// The update the runner should see for a `messages.affected*` answer.
pub(crate) fn affected_update(channel: Option<i64>, pts: i32, pts_count: i32) -> enums::Updates {
    let update = match channel {
        Some(channel_id) => {
            enums::Update::DeleteChannelMessages(Box::new(types::UpdateDeleteChannelMessages {
                channel_id,
                messages: Vec::new(),
                pts,
                pts_count,
            }))
        }
        None => enums::Update::DeleteMessages(Box::new(types::UpdateDeleteMessages {
            messages: Vec::new(),
            pts,
            pts_count,
        })),
    };
    enums::Updates::UpdateShort(Box::new(types::UpdateShort { update, date: 0 }))
}

/// A positive `topic_id`, `Ok(None)` when absent, `Err` for anything else.
fn topic_arg(args: &Args) -> Result<Option<i32>, ()> {
    match raw_arg(args, "topic_id") {
        Value::Null => Ok(None),
        Value::Number(n) => match n.as_i64() {
            Some(t) if t > 0 => i32::try_from(t).map(Some).map_err(|_| ()),
            _ => Err(()),
        },
        _ => Err(()),
    }
}

/// Checks one chat argument of a write tool that is not topic-aware.
async fn write_chat(app: &App, acc: &Account, tool: &str, args: &Args) -> Result<Target, String> {
    chat_arg(
        app,
        acc,
        tool,
        "chat_id",
        &raw_arg(args, "chat_id"),
        PolicyAction::Write,
    )
    .await
}

fn grouped_id(m: &Message) -> Option<i64> {
    m.as_message().and_then(|m| m.grouped_id)
}

// ---------------------------------------------------------------------------------------------
// delete_scheduled_message
// ---------------------------------------------------------------------------------------------

async fn delete_scheduled_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "delete_scheduled_message";
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        let args = &args;
        async move {
            let chat = match write_chat(app, &acc, TOOL, args).await {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let ids: Vec<i64> = args.get("message_ids")?;
            let reply = match delete_scheduled_body(&acc, &chat, &ids).await {
                Ok(text) => text,
                Err(f) => f.reply(TOOL)?,
            };
            Ok(reply)
        }
    })
    .await
}

async fn delete_scheduled_body(acc: &Account, chat: &Target, ids: &[i64]) -> Result<String, Fail> {
    if ids.is_empty() {
        return Ok("Error: message_ids must be a non-empty list.".into());
    }
    let entity = resolve_entity(acc, chat).await?;
    let req = functions::messages::DeleteScheduledMessages {
        peer: input_of(&entity)?,
        id: tl_ids(ids)?,
    };
    let result = acc.client.invoke(&req).await?;
    acc.client.feed_own_updates(&result);
    Ok(format!(
        "Deleted {} scheduled message(s) from chat {chat}.",
        ids.len()
    ))
}

// ---------------------------------------------------------------------------------------------
// forward_message / forward_messages
// ---------------------------------------------------------------------------------------------

/// The `from_chat_id` / `to_chat_id` pair of a forward tool, validated source first.
async fn forward_chats(
    app: &App,
    acc: &Account,
    tool: &str,
    args: &Args,
) -> Result<(Target, Target), String> {
    let from = chat_arg(
        app,
        acc,
        tool,
        "from_chat_id",
        &raw_arg(args, "from_chat_id"),
        PolicyAction::Write,
    )
    .await?;
    let to = chat_arg(
        app,
        acc,
        tool,
        "to_chat_id",
        &raw_arg(args, "to_chat_id"),
        PolicyAction::Write,
    )
    .await?;
    Ok((from, to))
}

/// Resolves both chats, refusing a blocklisted source.
async fn forward_entities(
    app: &App,
    acc: &Account,
    from: &Target,
    to: &Target,
) -> Result<(Entity, Entity), Fail> {
    if app.policy.is_blocked(Some(from.ident()), None) {
        return Err(Fail::Tool(FORWARD_BLOCKED.into()));
    }
    let from_entity = resolve_entity(acc, from).await?;
    if app
        .policy
        .is_blocked(Some(from.ident()), Some(&core_entity(&from_entity)))
    {
        return Err(Fail::Tool(FORWARD_BLOCKED.into()));
    }
    let to_entity = resolve_entity(acc, to).await?;
    Ok((from_entity, to_entity))
}

/// Resolves the unvalidated `send_as` argument (an id or a handle) to an input peer.
async fn send_as_peer(acc: &Account, value: &Value) -> Result<Option<enums::InputPeer>, Fail> {
    let target = match value {
        Value::Null => return Ok(None),
        Value::Number(n) => match n.as_i64() {
            Some(id) => Target::Id(id),
            None => return Err(Fail::Other("ValueError")),
        },
        Value::String(s) => Target::Handle(s.clone()),
        _ => return Err(Fail::Other("ValueError")),
    };
    let entity = resolve_entity(acc, &target).await?;
    Ok(Some(input_of(&entity)?))
}

/// Options of a routed forward request.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct RouteOpts {
    silent: bool,
    topic_id: Option<i32>,
    send_as: Option<enums::InputPeer>,
    drop_author: bool,
    drop_captions: bool,
    noforwards: bool,
    schedule_date: Option<i32>,
}

/// The forward options of `drop_captions`, `protect_content` and `schedule_date`.
#[derive(Default)]
struct CopyOpts {
    drop_captions: bool,
    noforwards: bool,
    schedule_date: Option<i32>,
}

impl CopyOpts {
    /// Reads the arguments; `Err` is the reply for a bad `schedule_date`.
    fn parse(args: &Args) -> Result<Self, String> {
        let schedule = super::send::opt_schedule(&raw_arg(args, "schedule_date"))?;
        Ok(Self {
            drop_captions: args.get("drop_captions").unwrap_or(false),
            noforwards: args.get("protect_content").unwrap_or(false),
            schedule_date: schedule.map(|d| i32::try_from(d.msg_timestamp()).unwrap_or(i32::MAX)),
        })
    }

    /// Whether any option is set (the forward then needs a routed request).
    const fn any(&self) -> bool {
        self.drop_captions || self.noforwards || self.schedule_date.is_some()
    }
}

/// The `messages.forwardMessages` request of a routed forward. Dropping captions also drops
/// the author, as Telegram only strips captions from copies.
fn forward_request(
    from_peer: enums::InputPeer,
    to_peer: enums::InputPeer,
    id: Vec<i32>,
    random_id: Vec<i64>,
    opts: &RouteOpts,
) -> functions::messages::ForwardMessages {
    functions::messages::ForwardMessages {
        silent: opts.silent,
        background: false,
        with_my_score: false,
        drop_author: opts.drop_author || opts.drop_captions,
        drop_media_captions: opts.drop_captions,
        noforwards: opts.noforwards,
        allow_paid_floodskip: false,
        from_ephemeral: false,
        from_peer,
        id,
        random_id,
        to_peer,
        top_msg_id: opts.topic_id,
        reply_to: None,
        schedule_date: opts.schedule_date,
        schedule_repeat_period: None,
        send_as: opts.send_as.clone(),
        quick_reply_shortcut: None,
        effect: None,
        video_timestamp: None,
        allow_paid_stars: None,
        suggested_post: None,
    }
}

/// One forward request; the new IDs Telegram returned for its random IDs, in request order.
async fn forward_with_options(
    acc: &Account,
    from: &Entity,
    to: &Entity,
    batch: &[i64],
    opts: &RouteOpts,
) -> Result<Vec<i64>, Fail> {
    let random: Vec<i64> = batch.iter().map(|_| random_id()).collect();
    let req = forward_request(
        input_of(from)?,
        input_of(to)?,
        tl_ids(batch)?,
        random.clone(),
        opts,
    );
    let result = acc.client.invoke(&req).await?;
    acc.client.feed_own_updates(&result);
    let updates: &[enums::Update] = match &result {
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        _ => &[],
    };
    let returned: HashMap<i64, i32> = updates
        .iter()
        .filter_map(|u| match u {
            enums::Update::MessageID(m) => Some((m.random_id, m.id)),
            _ => None,
        })
        .collect();
    Ok(random
        .iter()
        .filter_map(|r| returned.get(r).map(|&id| i64::from(id)))
        .collect())
}

/// The `message_id` argument of `forward_message`.
enum MessageIdArg {
    One(i64),
    Many(Vec<i64>),
}

impl std::fmt::Display for MessageIdArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::One(id) => write!(f, "{id}"),
            Self::Many(ids) => f.write_str(&list_str(ids)),
        }
    }
}

async fn forward_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "forward_message";
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        let args = &args;
        async move {
            let (from, to) = match forward_chats(app, &acc, TOOL, args).await {
                Ok(pair) => pair,
                Err(reply) => return Ok(reply),
            };
            let message_id = match raw_arg(args, "message_id") {
                Value::Array(_) => MessageIdArg::Many(args.get("message_id")?),
                _ => MessageIdArg::One(args.get("message_id")?),
            };
            let reply = match forward_message_body(app, &acc, args, &from, &to, &message_id).await {
                Ok(text) => text,
                Err(f) => f.reply(TOOL)?,
            };
            Ok(reply)
        }
    })
    .await
}

async fn forward_message_body(
    app: &App,
    acc: &Account,
    args: &Args,
    from: &Target,
    to: &Target,
    message_id: &MessageIdArg,
) -> Result<String, Fail> {
    let Ok(topic_id) = topic_arg(args) else {
        return Ok(TOPIC_ID_ERROR.into());
    };
    let expand_album: bool = args.get("expand_album").unwrap_or(true);
    let drop_author: bool = args.get("drop_author").unwrap_or(false);
    let silent: bool = args.get("silent").unwrap_or(false);
    let send_as = raw_arg(args, "send_as");
    let copy = match CopyOpts::parse(args) {
        Ok(c) => c,
        Err(reply) => return Ok(reply),
    };
    let (from_entity, to_entity) = forward_entities(app, acc, from, to).await?;

    let mut ids: Vec<i64> = match message_id {
        MessageIdArg::One(id) => vec![*id],
        MessageIdArg::Many(ids) => ids.clone(),
    };
    let mut expanded = false;
    if expand_album && let MessageIdArg::One(id) = message_id {
        let anchor = acc
            .client
            .get_messages_by_id(Some(peer_of(&from_entity)), &[tl_id(*id)?])
            .await?;
        if let Some(group) = anchor.first().and_then(Option::as_ref).and_then(grouped_id) {
            let window: Vec<i32> = (id - 9..id + 10).map(tl_id).collect::<Result<_, _>>()?;
            let neighbors = acc
                .client
                .get_messages_by_id(Some(peer_of(&from_entity)), &window)
                .await?;
            let mut siblings: Vec<i64> = neighbors
                .iter()
                .flatten()
                .filter(|m| grouped_id(m) == Some(group))
                .map(|m| i64::from(m.id()))
                .collect();
            siblings.sort_unstable();
            siblings.dedup();
            if siblings.len() > 1 {
                ids = siblings;
                expanded = true;
            }
        }
    }

    let mut destination_note = String::new();
    if topic_id.is_some() || !send_as.is_null() || drop_author || silent || copy.any() {
        let opts = RouteOpts {
            silent,
            topic_id,
            send_as: send_as_peer(acc, &send_as).await?,
            drop_author,
            drop_captions: copy.drop_captions,
            noforwards: copy.noforwards,
            schedule_date: copy.schedule_date,
        };
        let dest = forward_with_options(acc, &from_entity, &to_entity, &ids, &opts).await?;
        destination_note = format!(" Destination message IDs: {}.", ids_or_not_returned(&dest));
    } else {
        acc.client
            .forward_messages(
                peer_of(&to_entity),
                &tl_ids(&ids)?,
                peer_of(&from_entity),
                false,
            )
            .await?;
    }
    let count = ids.len();
    let summary = if count == 1 {
        format!("Message {message_id} forwarded from {from} to {to}.")
    } else if expanded {
        format!(
            "Album of {count} messages forwarded from {from} to {to} (auto-expanded from \
             message {message_id})."
        )
    } else {
        format!("{count} messages forwarded from {from} to {to}.")
    };
    Ok(summary + &destination_note)
}

/// Splits the IDs into requests of at most 100 that never split the selected messages of one
/// album.
async fn forward_batches(
    acc: &Account,
    source: &Entity,
    ids: &[i64],
) -> Result<Vec<Vec<i64>>, Fail> {
    if ids.len() <= FORWARD_MESSAGES_CHUNK {
        return Ok(vec![ids.to_vec()]);
    }
    let messages = acc
        .client
        .get_messages_by_id(Some(peer_of(source)), &tl_ids(ids)?)
        .await?;
    let by_id: HashMap<i64, Option<i64>> = messages
        .iter()
        .flatten()
        .map(|m| (i64::from(m.id()), grouped_id(m)))
        .collect();
    let missing: Vec<i64> = ids
        .iter()
        .copied()
        .filter(|id| !by_id.contains_key(id))
        .collect();
    if !missing.is_empty() {
        return Err(Fail::Tool(format!(
            "Source message IDs not found: {}. Nothing was forwarded.",
            list_str(&missing)
        )));
    }
    plan_forward_batches(ids, |id| by_id.get(&id).copied().flatten())
}

/// The packing step of [`forward_batches`], given each message's album id.
fn plan_forward_batches(
    ids: &[i64],
    album_of: impl Fn(i64) -> Option<i64>,
) -> Result<Vec<Vec<i64>>, Fail> {
    #[derive(PartialEq, Eq, Hash)]
    enum Key {
        Album(i64),
        Message(usize),
    }
    let mut order: Vec<Vec<i64>> = Vec::new();
    let mut index: HashMap<Key, usize> = HashMap::new();
    for (i, &id) in ids.iter().enumerate() {
        let key = album_of(id).map_or(Key::Message(i), Key::Album);
        let slot = *index.entry(key).or_insert_with(|| {
            order.push(Vec::new());
            order.len() - 1
        });
        if let Some(group) = order.get_mut(slot) {
            group.push(id);
        }
    }
    let mut batches: Vec<Vec<i64>> = vec![Vec::new()];
    for group in order {
        if group.len() > FORWARD_MESSAGES_CHUNK {
            return Err(Fail::Tool(
                "An album selection exceeds Telegram's per-request forward limit.".into(),
            ));
        }
        if batches
            .last()
            .is_some_and(|b| b.len() + group.len() > FORWARD_MESSAGES_CHUNK)
        {
            batches.push(Vec::new());
        }
        if let Some(last) = batches.last_mut() {
            last.extend(group);
        }
    }
    Ok(batches)
}

async fn forward_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "forward_messages";
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        let args = &args;
        async move {
            let (from, to) = match forward_chats(app, &acc, TOOL, args).await {
                Ok(pair) => pair,
                Err(reply) => return Ok(reply),
            };
            let ids: Vec<i64> = args.get("message_ids")?;
            let mut progress = ForwardProgress::default();
            let reply =
                match forward_messages_body(app, &acc, args, &from, &to, &ids, &mut progress).await
                {
                    Ok(text) => text,
                    Err(f) => {
                        let mut reply = f.reply(TOOL)?;
                        if !progress.acknowledged.is_empty() {
                            let _ = write!(
                                reply,
                                " Telegram acknowledged requests for source message IDs {}. \
                             Destination message IDs: {}. Check the destination before \
                             retrying an unconfirmed batch.",
                                list_str(&progress.acknowledged),
                                ids_or_not_returned(&progress.destination),
                            );
                            if !progress.unavailable.is_empty() {
                                let _ = write!(
                                    reply,
                                    " Source message IDs not forwarded: {}.",
                                    list_str(&progress.unavailable)
                                );
                            }
                        }
                        reply
                    }
                };
            Ok(reply)
        }
    })
    .await
}

#[derive(Default)]
struct ForwardProgress {
    acknowledged: Vec<i64>,
    destination: Vec<i64>,
    unavailable: Vec<i64>,
}

async fn forward_messages_body(
    app: &App,
    acc: &Account,
    args: &Args,
    from: &Target,
    to: &Target,
    ids: &[i64],
    progress: &mut ForwardProgress,
) -> Result<String, Fail> {
    if ids.is_empty() {
        return Ok("Error: message_ids must contain at least one id.".into());
    }
    let Ok(topic_id) = topic_arg(args) else {
        return Ok(TOPIC_ID_ERROR.into());
    };
    let silent: bool = args.get("silent").unwrap_or(false);
    let drop_author: bool = args.get("drop_author").unwrap_or(false);
    let send_as = raw_arg(args, "send_as");
    let copy = match CopyOpts::parse(args) {
        Ok(c) => c,
        Err(reply) => return Ok(reply),
    };
    let (from_entity, to_entity) = forward_entities(app, acc, from, to).await?;

    let routed = topic_id.is_some() || !send_as.is_null() || drop_author || copy.any();
    let opts = RouteOpts {
        silent,
        topic_id,
        send_as: send_as_peer(acc, &send_as).await?,
        drop_author,
        drop_captions: copy.drop_captions,
        noforwards: copy.noforwards,
        schedule_date: copy.schedule_date,
    };
    let batches = forward_batches(acc, &from_entity, ids).await?;
    for batch in batches {
        if routed {
            let dest = forward_with_options(acc, &from_entity, &to_entity, &batch, &opts).await?;
            progress.destination.extend(dest);
        } else {
            let forwarded = acc
                .client
                .forward_messages(
                    peer_of(&to_entity),
                    &tl_ids(&batch)?,
                    peer_of(&from_entity),
                    silent,
                )
                .await?;
            for (i, &id) in batch.iter().enumerate() {
                match forwarded.get(i).and_then(Option::as_ref) {
                    Some(m) => progress.destination.push(i64::from(m.id())),
                    None if i < forwarded.len() => progress.unavailable.push(id),
                    None => {}
                }
            }
        }
        progress.acknowledged.extend(batch);
    }

    let topic_note = topic_id.map_or(String::new(), |t| format!(" (topic {t})"));
    let route = format!("from {from} to {to}{topic_note}.");
    let summary = if routed && progress.destination.len() != ids.len() {
        format!(
            "Telegram acknowledged forward requests for {} IDs {route}",
            ids.len()
        )
    } else {
        let count = ids.len() - progress.unavailable.len();
        format!("{count} messages forwarded {route}")
    };
    if routed {
        return Ok(format!(
            "{summary} Destination message IDs: {}.",
            ids_or_not_returned(&progress.destination)
        ));
    }
    if !progress.unavailable.is_empty() {
        return Ok(format!(
            "{summary} Source message IDs not forwarded: {}.",
            list_str(&progress.unavailable)
        ));
    }
    Ok(summary)
}

// ---------------------------------------------------------------------------------------------
// Deleting
// ---------------------------------------------------------------------------------------------

/// The IDs that are not messages of this chat (always none for channels, where Telegram
/// scopes deletes itself).
pub(crate) async fn ids_outside_chat(
    acc: &Account,
    entity: &Entity,
    ids: &[i64],
) -> Result<Vec<i64>, ResolveError> {
    if is_channel(entity) {
        return Ok(Vec::new());
    }
    let Ok(wanted) = ids
        .iter()
        .map(|&id| i32::try_from(id))
        .collect::<Result<Vec<i32>, _>>()
    else {
        // An id Telegram cannot hold is never a message of the chat.
        return Ok(ids
            .iter()
            .copied()
            .filter(|&id| i32::try_from(id).is_err())
            .collect());
    };
    let found = acc
        .client
        .get_messages_by_id(Some(peer_of(entity)), &wanted)
        .await?;
    let confirmed: std::collections::HashSet<i64> =
        found.iter().flatten().map(|m| i64::from(m.id())).collect();
    Ok(ids
        .iter()
        .copied()
        .filter(|id| !confirmed.contains(id))
        .collect())
}

async fn delete_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "delete_message";
    let app = ctx.state();
    let account = account_arg(&args);
    with_account(app, account.clone(), false, |acc| {
        let args = &args;
        let account = account.as_deref();
        async move {
            let chat = match write_chat(app, &acc, TOOL, args).await {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let message_id: i64 = args.get("message_id")?;
            let audit = |outcome: &str| {
                record_audit(
                    TOOL,
                    &chat,
                    outcome,
                    account,
                    Some(vec![message_id]),
                    None,
                    None,
                );
            };
            let reply = match delete_message_body(&acc, &chat, message_id).await {
                Ok(Some(text)) => {
                    audit("refused: foreign message ID");
                    text
                }
                Ok(None) => {
                    audit("deleted");
                    format!("Message {message_id} deleted.")
                }
                Err(f) => {
                    audit(&format!("error: {}", f.class_name()));
                    f.reply(TOOL)?
                }
            };
            Ok(reply)
        }
    })
    .await
}

/// `Some(refusal)` when the message is not in the chat, `None` when it was deleted.
async fn delete_message_body(
    acc: &Account,
    chat: &Target,
    message_id: i64,
) -> Result<Option<String>, Fail> {
    let entity = resolve_entity(acc, chat).await?;
    if !ids_outside_chat(acc, &entity, &[message_id])
        .await?
        .is_empty()
    {
        return Ok(Some(format!(
            "Error: Message {message_id} is not in chat {chat}; nothing was deleted."
        )));
    }
    acc.client
        .delete_messages(Some(peer_of(&entity)), &[tl_id(message_id)?], true)
        .await?;
    Ok(None)
}

async fn delete_chat_history(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "delete_chat_history";
    let app = ctx.state();
    let account = account_arg(&args);
    with_account(app, account.clone(), false, |acc| {
        let args = &args;
        let account = account.as_deref();
        async move {
            let chat = match write_chat(app, &acc, TOOL, args).await {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let max_id: i64 = args.get("max_id").unwrap_or(0);
            let revoke: bool = args.get("revoke").unwrap_or(false);
            let mut extra = Map::new();
            extra.insert("max_id".into(), Value::from(max_id));
            let entity = match resolve_entity(&acc, &chat).await {
                Ok(e) => Ok(e),
                Err(e) => Err(Fail::from(e)),
            };
            let supergroup = entity.as_ref().is_ok_and(is_channel);
            if entity.as_ref().is_ok_and(is_broadcast) {
                record_audit(
                    TOOL,
                    &chat,
                    "refused: broadcast channel",
                    account,
                    None,
                    Some(revoke),
                    Some(extra),
                );
                return Ok(BROADCAST_HISTORY.to_owned());
            }
            let scope = match (revoke, supergroup) {
                (true, true) => "for everyone",
                (true, false) => "for both parties",
                (false, _) => "for you",
            };
            let (cleared, failure) = match entity {
                Ok(e) if supergroup => delete_channel_history(&acc, &e, max_id, revoke).await,
                Ok(e) => delete_history_body(&acc, &e, max_id, revoke).await,
                Err(f) => (HistoryCleared::default(), Some(f)),
            };
            let HistoryCleared {
                deleted,
                requests,
                offset,
                uncounted,
            } = cleared;
            extra.insert("pts_count".into(), Value::from(deleted));
            extra.insert("offset".into(), Value::from(offset));
            extra.insert("requests".into(), Value::from(requests));
            let reply = match failure {
                None => {
                    let outcome = if offset > 0 {
                        format!("stopped early {scope} (pts_count={deleted}, offset={offset})")
                    } else {
                        format!("cleared {scope} (pts_count={deleted}, offset={offset})")
                    };
                    record_audit(
                        TOOL,
                        &chat,
                        &outcome,
                        account,
                        None,
                        Some(revoke),
                        Some(extra),
                    );
                    if offset > 0 {
                        format!(
                            "Chat {chat} history partly cleared {scope}: {deleted} messages \
                             deleted in {requests} requests, then stopped while Telegram \
                             still reported more to delete. Call delete_chat_history again \
                             to continue."
                        )
                    } else if uncounted {
                        format!("Chat {chat} history cleared {scope}.")
                    } else {
                        format!("Chat {chat} history cleared {scope}: {deleted} messages deleted.")
                    }
                }
                Some(f) if f.rpc_class() == Some("ChatAdminRequiredError") => {
                    record_audit(
                        TOOL,
                        &chat,
                        "refused: ChatAdminRequiredError",
                        account,
                        None,
                        Some(revoke),
                        Some(extra),
                    );
                    "Error: Cannot delete chat history: admin privileges are required.".into()
                }
                Some(f) => {
                    record_audit(
                        TOOL,
                        &chat,
                        &format!("error: {}", f.class_name()),
                        account,
                        None,
                        Some(revoke),
                        Some(extra),
                    );
                    let text = f.reply(TOOL)?;
                    if requests > 0 {
                        let text =
                            format!("{text} {deleted} messages were deleted before the failure.");
                        crate::app::record_error(&text);
                        text
                    } else {
                        text
                    }
                }
            };
            Ok(reply)
        }
    })
    .await
}

/// The most `messages.deleteHistory` requests one call sends.
const HISTORY_ROUNDS_MAX: u32 = 100;

/// How far a history deletion got.
#[derive(Debug, Default)]
struct HistoryCleared {
    /// Messages deleted: the sum of the answers' `pts_count`.
    deleted: i64,
    /// Requests that succeeded.
    requests: u32,
    /// The last answer's `offset`: above zero when Telegram has more to delete.
    offset: i32,
    /// Telegram did not say how many messages went (a supergroup answer without the list).
    uncounted: bool,
}

/// The refusal for a broadcast channel, whose history Telegram does not clear.
const BROADCAST_HISTORY: &str = "Error: delete_chat_history cannot clear a broadcast channel: \
     Telegram clears the history of private chats, basic groups and supergroups only. Delete \
     the posts with delete_messages_bulk instead.";

fn is_broadcast(e: &Entity) -> bool {
    matches!(e, Entity::Chat(enums::Chat::Channel(c)) if !c.megagroup)
}

/// `channels.deleteHistory` for a supergroup: one request, which with `revoke` removes the
/// messages for everyone (that needs the right to delete messages) and otherwise only hides
/// them for this account. The count comes from the deletion update, when Telegram sends one.
async fn delete_channel_history(
    acc: &Account,
    entity: &Entity,
    max_id: i64,
    revoke: bool,
) -> (HistoryCleared, Option<Fail>) {
    let mut done = HistoryCleared {
        uncounted: true,
        ..HistoryCleared::default()
    };
    let req = match (input_of(entity), tl_id(max_id)) {
        (Ok(peer), Ok(max_id)) => match tg_client::entity::input_channel_of(&peer) {
            Some(channel) => functions::channels::DeleteHistory {
                for_everyone: revoke,
                channel,
                max_id,
            },
            None => return (done, Some(Fail::Other("NotAChannel"))),
        },
        (Err(f), _) | (_, Err(f)) => return (done, Some(f)),
    };
    let updates = match acc.client.invoke(&req).await {
        Ok(u) => u,
        Err(e) => return (done, Some(e.into())),
    };
    acc.client.feed_own_updates(&updates);
    done.requests = 1;
    let list: &[enums::Update] = match &updates {
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => &[],
    };
    for u in list {
        if let enums::Update::DeleteChannelMessages(d) = u {
            done.uncounted = false;
            done.deleted += i64::try_from(d.messages.len()).unwrap_or(i64::MAX);
        }
    }
    (done, None)
}

/// Repeats `messages.deleteHistory` while Telegram answers with a positive `offset` (more is
/// left), up to [`HISTORY_ROUNDS_MAX`] requests. Returns the progress and the failure that
/// stopped it, if any.
async fn delete_history_body(
    acc: &Account,
    entity: &Entity,
    max_id: i64,
    revoke: bool,
) -> (HistoryCleared, Option<Fail>) {
    let mut done = HistoryCleared::default();
    let req = match history_request(entity, max_id, revoke) {
        Ok(r) => r,
        Err(f) => return (done, Some(f)),
    };
    while done.requests < HISTORY_ROUNDS_MAX {
        let a = match acc.client.invoke(&req).await {
            Ok(enums::messages::AffectedHistory::AffectedHistory(a)) => a,
            Ok(_) => break,
            Err(e) => return (done, Some(e.into())),
        };
        acc.client
            .feed_own_updates(&affected_update(None, a.pts, a.pts_count));
        done.requests += 1;
        done.deleted += i64::from(a.pts_count);
        done.offset = a.offset;
        if a.offset <= 0 {
            break;
        }
    }
    (done, None)
}

/// The `messages.deleteHistory` request for a private chat or basic group.
fn history_request(
    entity: &Entity,
    max_id: i64,
    revoke: bool,
) -> Result<functions::messages::DeleteHistory, Fail> {
    Ok(functions::messages::DeleteHistory {
        just_clear: false,
        revoke,
        peer: input_of(entity)?,
        max_id: tl_id(max_id)?,
        min_date: None,
        max_date: None,
    })
}

/// One delete request; its `pts_count`.
async fn delete_message_batch(
    acc: &Account,
    entity: &Entity,
    ids: Vec<i32>,
    revoke: bool,
) -> Result<i32, Fail> {
    let input = input_of(entity)?;
    let channel = tg_client::entity::input_channel_of(&input);
    let channel_id = match &input {
        enums::InputPeer::Channel(c) if is_channel(entity) => Some(c.channel_id),
        _ => None,
    };
    let res = match (channel_id, channel) {
        (Some(_), Some(channel)) => {
            acc.client
                .invoke(&functions::channels::DeleteMessages { channel, id: ids })
                .await?
        }
        _ => {
            acc.client
                .invoke(&functions::messages::DeleteMessages { revoke, id: ids })
                .await?
        }
    };
    let enums::messages::AffectedMessages::AffectedMessages(a) = res else {
        return Ok(0);
    };
    acc.client
        .feed_own_updates(&affected_update(channel_id, a.pts, a.pts_count));
    Ok(a.pts_count)
}

#[derive(Default)]
struct DeleteProgress {
    acknowledged: usize,
    submitted: usize,
    pts_count: i64,
}

async fn delete_messages_bulk(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "delete_messages_bulk";
    let app = ctx.state();
    let account = account_arg(&args);
    with_account(app, account.clone(), false, |acc| {
        let args = &args;
        let account = account.as_deref();
        async move {
            let chat = match write_chat(app, &acc, TOOL, args).await {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let ids: Vec<i64> = args.get("message_ids")?;
            let revoke: bool = args.get("revoke").unwrap_or(true);
            let audit = |outcome: &str, extra: Option<Map<String, Value>>| {
                record_audit(
                    TOOL,
                    &chat,
                    outcome,
                    account,
                    Some(ids.clone()),
                    Some(revoke),
                    extra,
                );
            };
            let mut progress = DeleteProgress::default();
            let reply = match delete_bulk_body(&acc, &chat, &ids, revoke, &mut progress).await {
                Ok(Err(outside)) => {
                    audit(
                        &format!("refused: foreign message IDs {}", list_str(&outside)),
                        None,
                    );
                    let listed: Vec<String> = outside.iter().map(ToString::to_string).collect();
                    format!(
                        "Error: Message(s) {} are not in chat {chat}; nothing was deleted.",
                        listed.join(", ")
                    )
                }
                Ok(Ok(())) => {
                    let mut extra = Map::new();
                    extra.insert("pts_count".into(), Value::from(progress.pts_count));
                    audit(
                        &format!("deleted {} of {} messages", progress.pts_count, ids.len()),
                        Some(extra),
                    );
                    format!(
                        "Deleted {} of {} messages from chat {chat}.",
                        progress.pts_count,
                        ids.len()
                    )
                }
                Err(f) => {
                    let refusal = match f.rpc_class() {
                        Some("MessageIdInvalidError") => Some(
                            "Error: Cannot delete messages: one or more message IDs are invalid.",
                        ),
                        Some("ChatAdminRequiredError") => {
                            Some("Error: Cannot delete messages: admin privileges are required.")
                        }
                        _ => None,
                    };
                    let mut outcome = if refusal.is_some() {
                        "refused"
                    } else {
                        "error"
                    };
                    if progress.acknowledged > 0 {
                        outcome = "partial";
                    }
                    let mut extra = Map::new();
                    extra.insert(
                        "acknowledged_ids".into(),
                        Value::from(progress.acknowledged),
                    );
                    extra.insert("submitted_ids".into(), Value::from(progress.submitted));
                    extra.insert("pts_count".into(), Value::from(progress.pts_count));
                    audit(&format!("{outcome}: {}", f.class_name()), Some(extra));
                    let mut reply = match refusal {
                        Some(text) => text.to_owned(),
                        None => f.reply(TOOL)?,
                    };
                    if progress.acknowledged > 0 {
                        let _ = write!(
                            reply,
                            " Telegram acknowledged deletion requests for the first {} of {} \
                             IDs. Check the chat before retrying the failed batch.",
                            progress.acknowledged,
                            ids.len()
                        );
                        crate::app::record_error(&reply);
                    }
                    reply
                }
            };
            Ok(reply)
        }
    })
    .await
}

/// `Ok(Err(outside))` when some IDs are not in the chat; `Ok(Ok(()))` after every batch.
async fn delete_bulk_body(
    acc: &Account,
    chat: &Target,
    ids: &[i64],
    revoke: bool,
    progress: &mut DeleteProgress,
) -> Result<Result<(), Vec<i64>>, Fail> {
    let entity = resolve_entity(acc, chat).await?;
    let outside = ids_outside_chat(acc, &entity, ids).await?;
    if !outside.is_empty() {
        return Ok(Err(outside));
    }
    for batch in ids.chunks(DELETE_MESSAGES_CHUNK) {
        progress.submitted += batch.len();
        let pts = delete_message_batch(acc, &entity, tl_ids(batch)?, revoke).await?;
        progress.acknowledged += batch.len();
        progress.pts_count += i64::from(pts);
    }
    Ok(Ok(()))
}

// ---------------------------------------------------------------------------------------------
// Pinning
// ---------------------------------------------------------------------------------------------

async fn pin_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    pin_tool(ctx, args, "pin_message").await
}

async fn unpin_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    pin_tool(ctx, args, "unpin_message").await
}

async fn pin_tool(ctx: ToolContext<App>, args: Args, tool: &str) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        let args = &args;
        async move {
            let chat = match write_chat(app, &acc, tool, args).await {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let message_id: i64 = args.get("message_id")?;
            let pin = tool == "pin_message";
            let notify: bool = if pin {
                args.get("notify").unwrap_or(false)
            } else {
                false
            };
            let reply = match pin_body(&acc, &chat, message_id, notify, !pin).await {
                Ok(()) if pin => format!("Message {message_id} pinned in chat {chat}."),
                Ok(()) => format!("Message {message_id} unpinned in chat {chat}."),
                Err(f) => f.reply(tool)?,
            };
            Ok(reply)
        }
    })
    .await
}

/// Pins or unpins one message (an unpin of id 0 unpins everything).
async fn pin_body(
    acc: &Account,
    chat: &Target,
    message_id: i64,
    notify: bool,
    unpin: bool,
) -> Result<(), Fail> {
    let entity = resolve_entity(acc, chat).await?;
    let id = tl_id(message_id)?;
    if unpin && id < 0 {
        // Send a negative id as is; the client would unpin everything.

        let result = acc
            .client
            .invoke(&functions::messages::UpdatePinnedMessage {
                silent: !notify,
                unpin: true,
                pm_oneside: false,
                peer: input_of(&entity)?,
                id,
            })
            .await?;
        acc.client.feed_own_updates(&result);
        return Ok(());
    }
    acc.client
        .pin_message(peer_of(&entity), id, notify, unpin)
        .await?;
    Ok(())
}

async fn unpin_all_messages(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "unpin_all_messages";
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        let args = &args;
        async move {
            let chat = match write_chat(app, &acc, TOOL, args).await {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let result: Result<(), Fail> = async {
                let entity = resolve_entity(&acc, &chat).await?;
                acc.client
                    .pin_message(peer_of(&entity), 0, false, true)
                    .await?;
                Ok(())
            }
            .await;
            let reply = match result {
                Ok(()) => format!("All messages unpinned in chat {chat}."),
                Err(f) if f.rpc_class() == Some("ChatAdminRequiredError") => {
                    "Error: Cannot unpin messages: admin privileges are required.".into()
                }
                Err(f) => f.reply(TOOL)?,
            };
            Ok(reply)
        }
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// send_typing
// ---------------------------------------------------------------------------------------------

/// `(account, peer, topic)` of the typing calls in progress.
type TypingKey = (String, String, Option<i32>);

static ACTIVE_TYPING: Mutex<Vec<TypingKey>> = Mutex::new(Vec::new());

/// Holds a typing key and releases it when dropped (also when the call is cancelled).
struct TypingSlot(TypingKey);

impl TypingSlot {
    fn acquire(key: TypingKey) -> Option<Self> {
        let mut active = ACTIVE_TYPING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.contains(&key) {
            return None;
        }
        active.push(key.clone());
        Some(Self(key))
    }
}

impl Drop for TypingSlot {
    fn drop(&mut self) {
        let mut active = ACTIVE_TYPING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.retain(|k| k != &self.0);
    }
}

/// `ceil(seconds / 4)` ticks and the pause after each.
fn typing_plan(seconds: f64) -> (u32, f64) {
    let ticks = (seconds / TYPING_REFRESH_SECONDS).ceil().max(1.0);
    // `seconds` is at most 45, so `ticks` is at most 12.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = ticks as u32;
    (n, seconds / ticks)
}

async fn send_typing(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_typing";
    let app = ctx.state();
    with_account(app, account_arg(&args), false, |acc| {
        let args = &args;
        async move {
            let chat = match write_chat(app, &acc, TOOL, args).await {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            let reply = match send_typing_body(app, &acc, args, &chat).await {
                Ok(text) => text,
                Err(f) => f.reply(TOOL)?,
            };
            Ok(reply)
        }
    })
    .await
}

async fn send_typing_body(
    app: &App,
    acc: &Account,
    args: &Args,
    chat: &Target,
) -> Result<String, Fail> {
    let seconds = match raw_arg(args, "seconds") {
        Value::Null => Some(5.0),
        Value::Number(n) => n.as_f64(),
        _ => None,
    };
    let Some(seconds) = seconds.filter(|s| (0.5..=TYPING_MAX_SECONDS).contains(s)) else {
        return Ok(format!(
            "Error: seconds must be between 0.5 and {}.",
            tg_core::strconv::format_g(TYPING_MAX_SECONDS)
        ));
    };
    let Ok(topic_id) = topic_arg(args) else {
        return Ok(TOPIC_ID_ERROR.into());
    };
    let entity = resolve_entity(acc, chat).await?;
    let core = core_entity(&entity);
    if app.policy.allowlist_enabled()
        && !app
            .policy
            .is_allowed(Some(chat.ident()), Some(&core), PolicyAction::Write)
    {
        let err = app
            .policy
            .check_access(Some(chat.ident()), Some(&core), PolicyAction::Write);
        return Ok(privacy_refusal("send_typing", err.as_deref()));
    }
    let peer = input_of(&entity)?;
    let typing = functions::messages::SetTyping {
        peer: peer.clone(),
        top_msg_id: topic_id,
        action: enums::SendMessageAction::SendMessageTypingAction,
    };
    let cancel = functions::messages::SetTyping {
        peer: peer.clone(),
        top_msg_id: topic_id,
        action: enums::SendMessageAction::SendMessageCancelAction,
    };
    let Some(slot) = TypingSlot::acquire((acc.label.clone(), format!("{peer:?}"), topic_id)) else {
        return Ok("Error: a typing operation is already active for this chat/topic.".into());
    };
    let no_sleep = CallOpts {
        flood_sleep_threshold: Some(Duration::ZERO),
        ..CallOpts::default()
    };
    let (ticks, interval) = typing_plan(seconds);
    let show = async {
        for _ in 0..ticks {
            if !acc.client.invoke_with(&typing, no_sleep).await? {
                return Err(Fail::Other("RuntimeError"));
            }
            tokio::time::sleep(Duration::from_secs_f64(interval)).await;
        }
        Ok(())
    };
    let shown = match tokio::time::timeout(TYPING_OPERATION_TIMEOUT, show).await {
        Ok(r) => r,
        Err(_) => Err(Fail::Other("TimeoutError")),
    };
    let cleanup = tokio::time::timeout(
        TYPING_CLEANUP_TIMEOUT,
        acc.client.invoke_with(&cancel, no_sleep),
    )
    .await;
    let cleanup_ok = if let Ok(Ok(accepted)) = cleanup {
        accepted
    } else {
        tracing::warn!("Could not clear typing indicator");
        false
    };
    drop(slot);
    shown?;
    if !cleanup_ok {
        return Ok(
            "Typing requests accepted, but clearing the indicator could not be confirmed.".into(),
        );
    }
    Ok(format!(
        "Typing requests accepted in chat {chat} for {}s; indicator cleared.",
        tg_core::strconv::format_g(seconds)
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn lists_print_like_reference() {
        assert_eq!(list_str(&[]), "[]");
        assert_eq!(list_str(&[1, -2, 3]), "[1, -2, 3]");
        assert_eq!(ids_or_not_returned(&[]), "not returned by Telegram");
        assert_eq!(ids_or_not_returned(&[7]), "[7]");
        assert_eq!(MessageIdArg::Many(vec![5]).to_string(), "[5]");
        assert_eq!(MessageIdArg::One(5).to_string(), "5");
    }

    #[test]
    fn small_forward_list_is_one_batch() {
        let ids: Vec<i64> = (1..=3).collect();
        let b = plan_forward_batches(&ids, |_| None).ok().unwrap();
        assert_eq!(b, vec![vec![1, 2, 3]]);
    }

    #[test]
    fn albums_stay_together() {
        // 99 single messages, then an album of 3 whose members are interleaved.
        let mut ids: Vec<i64> = (1..=99).collect();
        ids.splice(1..1, [1000, 1001]);
        ids.push(1002);
        let album = |id: i64| (id >= 1000).then_some(7);
        let b = plan_forward_batches(&ids, album).ok().unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].len(), 100);
        assert_eq!(&b[0][..5], &[1, 1000, 1001, 1002, 2]);
        assert_eq!(b[1], vec![98, 99]);
    }

    #[test]
    fn oversized_album_is_refused() {
        let ids: Vec<i64> = (1..=101).collect();
        match plan_forward_batches(&ids, |_| Some(1)) {
            Err(Fail::Tool(t)) => {
                assert_eq!(
                    t,
                    "An album selection exceeds Telegram's per-request forward limit."
                );
            }
            _ => panic!("expected a refusal"),
        }
    }

    #[test]
    fn typing_ticks() {
        assert_eq!(typing_plan(5.0), (2, 2.5));
        assert_eq!(typing_plan(4.0), (1, 4.0));
        assert_eq!(typing_plan(0.5), (1, 0.5));
        assert_eq!(typing_plan(45.0).0, 12);
    }

    fn args(v: &serde_json::Value) -> Args {
        Args::from_validated(v.as_object().cloned().unwrap_or_default())
    }

    #[test]
    fn copy_options() {
        let none = CopyOpts::parse(&args(&serde_json::json!({}))).unwrap();
        assert!(!none.any());
        let copy = CopyOpts::parse(&args(&serde_json::json!({
            "drop_captions": true,
            "protect_content": true,
            "schedule_date": 1_893_456_000_i64,
        })))
        .unwrap();
        assert!(copy.any());
        assert!(copy.drop_captions && copy.noforwards);
        assert_eq!(copy.schedule_date, Some(1_893_456_000));
        let past = CopyOpts::parse(&args(&serde_json::json!({"schedule_date": "2001-01-01"})));
        assert!(past.is_err());
    }

    #[test]
    fn routed_forward_request() {
        let opts = RouteOpts {
            drop_captions: true,
            noforwards: true,
            schedule_date: Some(1_900_000_000),
            topic_id: Some(7),
            ..RouteOpts::default()
        };
        let req = forward_request(
            enums::InputPeer::InputPeerSelf,
            enums::InputPeer::Empty,
            vec![1, 2],
            vec![10, 20],
            &opts,
        );
        assert!(req.drop_author && req.drop_media_captions && req.noforwards);
        assert_eq!(req.schedule_date, Some(1_900_000_000));
        assert_eq!(req.top_msg_id, Some(7));
        assert_eq!((req.id, req.random_id), (vec![1, 2], vec![10, 20]));
        let plain = forward_request(
            enums::InputPeer::InputPeerSelf,
            enums::InputPeer::Empty,
            vec![1],
            vec![10],
            &RouteOpts::default(),
        );
        assert!(!plain.drop_author && !plain.drop_media_captions && !plain.noforwards);
        assert_eq!(plain.schedule_date, None);
    }
}
