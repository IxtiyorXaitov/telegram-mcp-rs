//! Event tools: incoming-message tracking with a settle window,
//! and the incoming feed file.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tg_client::{Entity, PeerRef};
use tg_core::json::dumps_value;
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::sanitize_name;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tg_updates::{Batch, Item};
use tl_api::enums;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::app::{App, Target, core_entity, error_reply, resolve_entity, validate_target};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("wait_for_new_message", wait_for_new_message)?;
    reg.register("wait_for_settled_message", wait_for_settled_message)?;
    reg.register("enable_incoming_feed", enable_incoming_feed)?;
    reg.register("disable_incoming_feed", disable_incoming_feed)?;
    reg.register("incoming_feed_status", incoming_feed_status)?;
    reg.register("wait_for_events", wait_for_events)?;
    reg.register("get_messages_after", get_messages_after)?;
    reg.register("get_messages_after_batch", get_messages_after_batch)?;
    Ok(())
}

const FEED_FILE_ENV: &str = "TELEGRAM_EVENT_FEED_FILE";

/// One chat's burst of incoming messages that has not been consumed yet.
#[derive(Debug, Clone)]
struct Pending {
    first_ts: Instant,
    last_ts: Instant,
    count: u64,
    first_id: i32,
    last_id: i32,
    name: String,
    username: Option<String>,
}

struct Feed {
    task: Option<JoinHandle<()>>,
    settle_ms: i64,
    autostart_done: bool,
}

/// Process-wide event state.
struct State {
    pending: Mutex<IndexMap<i64, Pending>>,
    activity: Notify,
    feed: Mutex<Feed>,
}

fn state() -> &'static State {
    static STATE: OnceLock<State> = OnceLock::new();
    STATE.get_or_init(|| State {
        pending: Mutex::new(IndexMap::new()),
        activity: Notify::new(),
        feed: Mutex::new(Feed {
            task: None,
            settle_ms: 6000,
            autostart_done: false,
        }),
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn chat_allowed(app: &App, chat_id: i64, entity: Option<&Entity>) -> bool {
    if !app.policy.has_chat_policy() {
        return true;
    }
    let core = entity.map(core_entity);
    app.policy.is_allowed(
        Some(ChatIdent::Int(chat_id)),
        core.as_ref(),
        PolicyAction::Read,
    )
}

/// Starts consuming the update batches of every account, now for those already connected and
/// later for each one that connects. Must run once at start-up: the update runner stalls when
/// nobody reads its output.
pub fn start_dispatch(app: &Arc<App>) {
    let weak = Arc::downgrade(app);
    app.accounts.on_connect(move |acc| {
        let Some(app) = weak.upgrade() else { return };
        let acc = Arc::clone(acc);
        tokio::spawn(async move {
            loop {
                let batch = { acc.updates.lock().await.recv().await };
                let Some(batch) = batch else { break };
                on_batch(&app, &acc, batch).await;
            }
        });
    });
}

/// The parts of a new message the event handlers need.
struct NewMessage {
    id: i32,
    out: bool,
    /// Private chat with this user (the other side).
    private_user: Option<i64>,
}

fn new_messages(batch: &Batch) -> Vec<NewMessage> {
    let mut out = Vec::new();
    let from_message = |m: &enums::Message| -> Option<NewMessage> {
        let enums::Message::Message(m) = m else {
            return None;
        };
        let private_user = match &m.peer_id {
            enums::Peer::User(p) => Some(p.user_id),
            _ => None,
        };
        Some(NewMessage {
            id: m.id,
            out: m.out,
            private_user,
        })
    };
    for item in &batch.updates {
        match item {
            Item::Update(enums::Update::NewMessage(u)) => out.extend(from_message(&u.message)),
            Item::Update(enums::Update::NewChannelMessage(u)) => {
                out.extend(from_message(&u.message));
            }
            Item::ShortMessage(m) => {
                out.push(NewMessage {
                    id: m.id,
                    out: m.out,
                    private_user: Some(m.user_id),
                });
            }
            Item::ShortChatMessage(m) => {
                out.push(NewMessage {
                    id: m.id,
                    out: m.out,
                    private_user: None,
                });
            }
            _ => {}
        }
    }
    out
}

async fn on_batch(app: &Arc<App>, acc: &Arc<Account>, batch: Batch) {
    let map = tg_client::messages::entity_map(&batch.users, &batch.chats);
    log_message_events(app, acc, &batch, &map).await;
    for m in new_messages(&batch) {
        if m.out {
            continue;
        }
        let Some(user_id) = m.private_user else {
            continue;
        };
        let sender = match map.get(&user_id) {
            Some(e) => Some(e.clone()),
            None => acc.client.get_entity(PeerRef::Id(user_id)).await.ok(),
        };
        on_new_incoming(app, user_id, m.id, sender.as_ref());
    }
}

/// Records incoming private messages from people (not bots, not self).
fn on_new_incoming(app: &App, chat_id: i64, msg_id: i32, sender: Option<&Entity>) {
    let Some(sender) = sender else { return };
    let Entity::User(user) = sender else { return };
    if user.bot || user.is_self {
        return;
    }
    if !chat_allowed(app, chat_id, Some(sender)) {
        return;
    }
    let now = Instant::now();
    {
        let mut pending = lock(&state().pending);
        if let Some(rec) = pending.get_mut(&chat_id) {
            rec.last_ts = rec.last_ts.max(now);
            rec.first_id = rec.first_id.min(msg_id);
            rec.last_id = rec.last_id.max(msg_id);
            rec.count += 1;
        } else {
            let name = tg_client::dialogs::display_name(sender);
            pending.insert(
                chat_id,
                Pending {
                    first_ts: now,
                    last_ts: now,
                    count: 1,
                    first_id: msg_id,
                    last_id: msg_id,
                    name: if name.is_empty() {
                        chat_id.to_string()
                    } else {
                        name
                    },
                    username: user.username.clone(),
                },
            );
        }
    }
    maybe_autostart_feed(app);
    state().activity.notify_waiters();
}

/// Finds a chat quiet for `settle`, or how long until the soonest one will be.
fn scan_settled(
    app: &App,
    pending: &IndexMap<i64, Pending>,
    now: Instant,
    settle: Duration,
    only: Option<i64>,
) -> (Option<i64>, Option<Duration>) {
    let mut soonest: Option<Duration> = None;
    for (&cid, rec) in pending {
        if !chat_allowed(app, cid, None) {
            continue;
        }
        if only.is_some_and(|o| o != cid) {
            continue;
        }
        let quiet = now.saturating_duration_since(rec.last_ts);
        if quiet >= settle {
            return (Some(cid), None);
        }
        let rem = settle.saturating_sub(quiet);
        if soonest.is_none_or(|s| rem < s) {
            soonest = Some(rem);
        }
    }
    (None, soonest)
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// The event record of a settled chat: message count, first and last ids, burst length.
fn burst_summary(chat_id: i64, rec: &Pending) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("event".into(), Value::Bool(true));
    m.insert("chat_id".into(), json!(chat_id));
    m.insert("name".into(), Value::String(sanitize_name(&rec.name)));
    m.insert(
        "username".into(),
        rec.username.clone().map_or(Value::Null, Value::String),
    );
    m.insert("message_count".into(), json!(rec.count));
    m.insert("first_message_id".into(), json!(rec.first_id));
    m.insert("last_message_id".into(), json!(rec.last_id));
    let burst = rec
        .last_ts
        .saturating_duration_since(rec.first_ts)
        .as_secs_f64();
    m.insert("burst_seconds".into(), json!(round2(burst)));
    m
}

fn timeout_reply(target: Option<i64>) -> String {
    dumps_value(&json!({"event": false, "reason": "timeout", "waiting_for": target}))
}

/// The marked chat id to wait for, or `None` for any chat.
async fn wait_target(
    app: &App,
    tool: &str,
    args: &Args,
) -> Result<(Option<i64>, Option<Arc<Account>>), String> {
    let account = crate::app::account_arg(args);
    let acc = app.account(account.as_deref()).ok();
    let Some(raw) = args.raw("chat_id").filter(|v| !v.is_null()) else {
        return Ok((None, acc));
    };
    let target = validate_target(
        app,
        acc.as_deref(),
        tool,
        "chat_id",
        raw,
        PolicyAction::Read,
    )
    .await?;
    if raw.as_str() == Some("") {
        return Ok((None, acc));
    }
    let id = match &target {
        Target::Id(id) | Target::Alias { id, .. } => *id,
        Target::Handle(_) => {
            let acc = app.account(account.as_deref()).map_err(|e| e.clone())?;
            match resolve_entity(&acc, &target).await {
                Ok(e) => e.marked_id().unwrap_or_default(),
                Err(e) => return Err(error_reply(tool, &e)),
            }
        }
    };
    Ok((Some(id), acc))
}

fn f64_arg(args: &Args, name: &str, default: f64) -> f64 {
    args.raw(name).and_then(Value::as_f64).unwrap_or(default)
}

async fn wait_for_new_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let (target, _) = match wait_target(app, "wait_for_new_message", &args).await {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let deadline = wait_deadline(f64_arg(&args, "timeout", 50.0));
    loop {
        let notified = state().activity.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let chats: Vec<Value> = {
            let pending = lock(&state().pending);
            pending
                .iter()
                .filter(|(cid, _)| {
                    target.is_none_or(|t| t == **cid) && chat_allowed(app, **cid, None)
                })
                .map(|(cid, rec)| {
                    json!({
                        "chat_id": cid,
                        "name": sanitize_name(&rec.name),
                        "username": rec.username,
                        "count": rec.count,
                        "last_message_id": rec.last_id,
                    })
                })
                .collect()
        };
        if !chats.is_empty() {
            return Ok(dumps_value(&json!({"event": true, "pending_chats": chats})));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(timeout_reply(target));
        }
        if tokio::time::timeout(deadline.saturating_duration_since(now), notified)
            .await
            .is_err()
        {
            return Ok(timeout_reply(target));
        }
    }
}

async fn wait_for_settled_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let (target, _) = match wait_target(app, "wait_for_settled_message", &args).await {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let settle = Duration::try_from_secs_f64(f64_arg(&args, "settle_ms", 6000.0).max(0.0) / 1000.0)
        .unwrap_or_default();
    let deadline = wait_deadline(f64_arg(&args, "max_wait_ms", 50000.0) / 1000.0);
    loop {
        let notified = state().activity.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let now = Instant::now();
        let soonest = {
            let mut pending = lock(&state().pending);
            let (settled, soonest) = scan_settled(app, &pending, now, settle, target);
            if let Some(cid) = settled
                && let Some(rec) = pending.shift_remove(&cid)
            {
                return Ok(dumps_value(&Value::Object(burst_summary(cid, &rec))));
            }
            soonest
        };
        if now >= deadline {
            return Ok(timeout_reply(target));
        }
        let remaining = deadline.saturating_duration_since(now);
        if let Some(soonest) = soonest {
            tokio::time::sleep(soonest.min(remaining)).await;
        } else if tokio::time::timeout(remaining, notified).await.is_err() {
            return Ok(timeout_reply(target));
        }
    }
}

// --- Per-message event log (bridges) ---

const EVENT_LOG_DEFAULT_SIZE: usize = 2000;
const EVENT_WAIT_MAX_SECONDS: f64 = 100.0;
const EVENT_WAIT_TOOL_MARGIN_SECONDS: f64 = 5.0;
const EVENT_BATCH_MAX: i64 = 500;

struct EventRec {
    seq: u64,
    account: String,
    chat_id: i64,
    chat: Option<Entity>,
    fields: Map<String, Value>,
}

struct EventLog {
    size: usize,
    ring: std::collections::VecDeque<EventRec>,
    seq: u64,
    boot: String,
    signal: Arc<Notify>,
}

fn event_log() -> &'static Mutex<EventLog> {
    static LOG: OnceLock<Mutex<EventLog>> = OnceLock::new();
    LOG.get_or_init(|| {
        let mut boot = [0u8; 8];
        let _ = getrandom::fill(&mut boot);
        Mutex::new(EventLog {
            size: event_log_size(),
            ring: std::collections::VecDeque::new(),
            seq: 0,
            boot: boot.iter().fold(String::new(), |mut acc, b| {
                use std::fmt::Write as _;
                let _ = write!(acc, "{b:02x}");
                acc
            }),
            signal: Arc::new(Notify::new()),
        })
    })
}

/// `TELEGRAM_EVENT_LOG_SIZE` (0 turns the log off).
fn event_log_size() -> usize {
    match env("TELEGRAM_EVENT_LOG_SIZE").filter(|v| !v.is_empty()) {
        None => EVENT_LOG_DEFAULT_SIZE,
        Some(raw) => match tg_core::strconv::parse_int(&raw).and_then(|i| i.as_i64()) {
            Some(n) if n >= 0 => usize::try_from(n).unwrap_or(usize::MAX),
            _ => {
                tracing::warn!("Invalid TELEGRAM_EVENT_LOG_SIZE; using the default size.");
                EVENT_LOG_DEFAULT_SIZE
            }
        },
    }
}

fn iso_utc(unix: i32) -> String {
    tg_core::time::isoformat_utc(i64::from(unix)).replace("+00:00", "Z")
}

/// `message_reply_id`.
fn reply_id(header: Option<&enums::MessageReplyHeader>) -> Option<i32> {
    let Some(enums::MessageReplyHeader::MessageReplyHeader(h)) = header else {
        return None;
    };
    let id = h.reply_to_msg_id.filter(|i| *i != 0)?;
    if h.forum_topic && h.reply_to_top_id.is_none_or(|t| t == 0 || t == id) {
        return None;
    }
    Some(id)
}

/// `message_topic_id`.
fn topic_id(
    id: i32,
    header: Option<&enums::MessageReplyHeader>,
    topic_create: bool,
    forum: bool,
) -> Option<i32> {
    if !forum {
        return None;
    }
    if topic_create {
        return Some(id);
    }
    if let Some(enums::MessageReplyHeader::MessageReplyHeader(h)) = header
        && h.forum_topic
    {
        return h.reply_to_top_id.filter(|t| *t != 0).or(h.reply_to_msg_id);
    }
    Some(1)
}

/// What the log records for one message.
#[allow(clippy::struct_excessive_bools)]
struct Facts<'a> {
    id: i32,
    out: bool,
    mentioned: bool,
    date: i32,
    peer: enums::Peer,
    sender_id: Option<i64>,
    reply_to: Option<&'a enums::MessageReplyHeader>,
    service: bool,
    topic_create: bool,
}

fn facts_of<'a>(item: &'a Item, self_id: Option<i64>) -> Option<Facts<'a>> {
    let peer_id = |p: &enums::Peer| match p {
        enums::Peer::User(u) => u.user_id,
        enums::Peer::Chat(c) => c.chat_id,
        enums::Peer::Channel(c) => c.channel_id,
        _ => 0,
    };
    let from_message = |m: &'a enums::Message| -> Option<Facts<'a>> {
        match m {
            enums::Message::Message(m) => {
                let sender = m
                    .from_id
                    .as_ref()
                    .map(peer_id)
                    .or_else(|| match &m.peer_id {
                        enums::Peer::User(u) => Some(if m.out {
                            self_id.unwrap_or(u.user_id)
                        } else {
                            u.user_id
                        }),
                        _ => None,
                    });
                Some(Facts {
                    id: m.id,
                    out: m.out,
                    mentioned: m.mentioned,
                    date: m.date,
                    peer: m.peer_id.clone(),
                    sender_id: sender,
                    reply_to: m.reply_to.as_ref(),
                    service: false,
                    topic_create: false,
                })
            }
            enums::Message::Service(m) => {
                let sender = m.from_id.as_ref().map(peer_id);
                Some(Facts {
                    id: m.id,
                    out: m.out,
                    mentioned: m.mentioned,
                    date: m.date,
                    peer: m.peer_id.clone(),
                    sender_id: sender,
                    reply_to: m.reply_to.as_ref(),
                    service: true,
                    topic_create: matches!(m.action, enums::MessageAction::TopicCreate(_)),
                })
            }
            _ => None,
        }
    };
    match item {
        Item::Update(enums::Update::NewMessage(u)) => from_message(&u.message),
        Item::Update(enums::Update::NewChannelMessage(u)) => from_message(&u.message),
        Item::ShortMessage(m) => Some(Facts {
            id: m.id,
            out: m.out,
            mentioned: m.mentioned,
            date: m.date,
            peer: enums::Peer::User(Box::new(tl_api::types::PeerUser { user_id: m.user_id })),
            sender_id: Some(if m.out {
                self_id.unwrap_or(m.user_id)
            } else {
                m.user_id
            }),
            reply_to: m.reply_to.as_ref(),
            service: false,
            topic_create: false,
        }),
        Item::ShortChatMessage(m) => Some(Facts {
            id: m.id,
            out: m.out,
            mentioned: m.mentioned,
            date: m.date,
            peer: enums::Peer::Chat(Box::new(tl_api::types::PeerChat { chat_id: m.chat_id })),
            sender_id: Some(m.from_id),
            reply_to: m.reply_to.as_ref(),
            service: false,
            topic_create: false,
        }),
        _ => None,
    }
}

/// Appends the private, group and supergroup messages of a batch that pass the chat policy
/// to the event log, when the log is enabled.
async fn log_message_events(
    app: &Arc<App>,
    acc: &Arc<Account>,
    batch: &Batch,
    map: &std::collections::HashMap<i64, Entity>,
) {
    if lock(event_log()).size == 0 {
        return;
    }
    let self_id = acc.client.store().session().self_user().map(|u| u.id);
    for item in &batch.updates {
        let Some(f) = facts_of(item, self_id) else {
            continue;
        };
        let (kind, chat_id, mut chat) = match &f.peer {
            enums::Peer::User(u) => ("private", u.user_id, map.get(&u.user_id).cloned()),
            enums::Peer::Chat(c) => ("group", -c.chat_id, map.get(&c.chat_id).cloned()),
            enums::Peer::Channel(c) => {
                let mut chat = map.get(&c.channel_id).cloned();
                if chat.is_none() {
                    chat = acc
                        .client
                        .get_entity(PeerRef::Peer(tg_session::PeerKind::Channel, c.channel_id))
                        .await
                        .ok();
                }
                let mega =
                    matches!(&chat, Some(Entity::Chat(enums::Chat::Channel(ch))) if ch.megagroup);
                if !mega {
                    continue;
                }
                ("supergroup", -1_000_000_000_000 - c.channel_id, chat)
            }
            _ => continue,
        };
        if app.policy.has_chat_policy() && !chat_allowed(app, chat_id, chat.as_ref()) {
            if chat.is_none() {
                chat = acc.client.get_entity(PeerRef::Id(chat_id)).await.ok();
            }
            if !chat_allowed(app, chat_id, chat.as_ref()) {
                continue;
            }
        }
        let sender = f.sender_id.and_then(|id| map.get(&id));
        let name = sender
            .map(tg_client::dialogs::display_name)
            .filter(|n| !n.is_empty());
        let sender_bot = matches!(sender, Some(Entity::User(u)) if u.bot);
        let forum = matches!(&chat, Some(Entity::Chat(enums::Chat::Channel(ch))) if ch.forum);
        let addressed = !f.out && (kind == "private" || f.mentioned);
        let mut fields = Map::new();
        fields.insert("account".into(), Value::String(acc.label.clone()));
        fields.insert("chat_id".into(), json!(chat_id));
        fields.insert("chat_type".into(), json!(kind));
        fields.insert("message_id".into(), json!(f.id));
        fields.insert("sender_id".into(), json!(f.sender_id));
        fields.insert("sender_name".into(), json!(name.map(|n| sanitize_name(&n))));
        fields.insert("sender_bot".into(), json!(sender_bot));
        fields.insert("out".into(), json!(f.out));
        fields.insert("addressed".into(), json!(addressed));
        fields.insert(
            "topic".into(),
            json!(topic_id(f.id, f.reply_to, f.topic_create, forum)),
        );
        fields.insert("reply_to".into(), json!(reply_id(f.reply_to)));
        fields.insert("service".into(), json!(f.service));
        fields.insert("date".into(), json!(iso_utc(f.date)));
        let mut log = lock(event_log());
        log.seq += 1;
        let seq = log.seq;
        fields.insert("seq".into(), json!(seq));
        log.ring.push_back(EventRec {
            seq,
            account: acc.label.clone(),
            chat_id,
            chat,
            fields,
        });
        while log.ring.len() > log.size.max(1) {
            log.ring.pop_front();
        }
        let signal = std::mem::replace(&mut log.signal, Arc::new(Notify::new()));
        signal.notify_waiters();
    }
}

/// The logged events after `after_seq` for the chat and account asked for, up to `limit`, and
/// whether older events were dropped from the log in between.
fn select_events(
    app: &App,
    log: &EventLog,
    after_seq: i64,
    target: Option<i64>,
    account: Option<&str>,
    limit: usize,
) -> (Vec<Value>, bool) {
    let seq = i64::try_from(log.seq).unwrap_or(i64::MAX);
    let oldest = log
        .ring
        .front()
        .map_or(seq + 1, |r| i64::try_from(r.seq).unwrap_or(i64::MAX));
    let gap = after_seq + 1 < oldest && after_seq < seq;
    let label = account.map(tg_core::account::canonical_account_label);
    let multi = app.accounts.is_multi();
    let mut picked = Vec::new();
    for rec in &log.ring {
        if i64::try_from(rec.seq).unwrap_or(i64::MAX) <= after_seq {
            continue;
        }
        if target.is_some_and(|t| t != rec.chat_id) {
            continue;
        }
        if label.as_deref().is_some_and(|l| l != rec.account) {
            continue;
        }
        if !chat_allowed(app, rec.chat_id, rec.chat.as_ref()) {
            continue;
        }
        let public: Map<String, Value> = rec
            .fields
            .iter()
            .filter(|(k, v)| !v.is_null() && (multi || k.as_str() != "account"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        picked.push(Value::Object(public));
        if picked.len() >= limit {
            break;
        }
    }
    (picked, gap)
}

fn event_wait_ceiling() -> f64 {
    let timeout = env("TELEGRAM_TOOL_TIMEOUT_SECONDS")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(55.0);
    (EVENT_WAIT_MAX_SECONDS.min(timeout - EVENT_WAIT_TOOL_MARGIN_SECONDS)).max(0.0)
}

/// How long a wait tool may block for a requested number of seconds: at most `ceiling`, and
/// nothing for a negative or NaN request.
fn bounded_wait(seconds: f64, ceiling: f64) -> Duration {
    let seconds = if seconds.is_nan() { 0.0 } else { seconds };
    Duration::try_from_secs_f64(seconds.clamp(0.0, ceiling.max(0.0))).unwrap_or_default()
}

/// The deadline of a wait tool asked to wait `seconds`, bounded by [`event_wait_ceiling`]
/// (every wait tool shares the ceiling, so none outlives the tool-call timeout).
fn wait_deadline(seconds: f64) -> Instant {
    let now = Instant::now();
    now.checked_add(bounded_wait(seconds, event_wait_ceiling()))
        .unwrap_or(now)
}

fn event_reply(boot: &str, extra: &[(&str, Value)]) -> String {
    let mut m = Map::new();
    m.insert("boot".into(), Value::String(boot.to_owned()));
    for (k, v) in extra {
        m.insert((*k).to_owned(), v.clone());
    }
    dumps_value(&Value::Object(m))
}

async fn wait_for_events(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let tool = "wait_for_events";
    let account = crate::app::account_arg(&args);
    let (target, _) = match wait_target(app, tool, &args).await {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let limit = args
        .raw("limit")
        .and_then(Value::as_i64)
        .unwrap_or(100)
        .clamp(1, EVENT_BATCH_MAX);
    let limit = usize::try_from(limit).unwrap_or(1);
    let timeout = f64_arg(&args, "timeout", 50.0);
    let after_seq = args.raw("after_seq").and_then(Value::as_i64).unwrap_or(0);
    let boot_arg = args.raw("boot").and_then(Value::as_str).map(str::to_owned);
    let (boot, seq) = {
        let log = lock(event_log());
        (log.boot.clone(), i64::try_from(log.seq).unwrap_or(i64::MAX))
    };
    if after_seq < 0 {
        return Ok(event_reply(
            &boot,
            &[
                ("gap", json!(false)),
                ("last_seq", json!(seq)),
                ("events", json!([])),
            ],
        ));
    }
    if boot_arg
        .as_deref()
        .is_some_and(|b| !b.is_empty() && b != boot)
        || after_seq > seq
    {
        return Ok(event_reply(
            &boot,
            &[
                ("reset", json!(true)),
                ("gap", json!(true)),
                ("last_seq", json!(seq)),
                ("events", json!([])),
            ],
        ));
    }
    let deadline = wait_deadline(timeout);
    loop {
        let (signal, picked, gap, seq) = {
            let log = lock(event_log());
            let (picked, gap) =
                select_events(app, &log, after_seq, target, account.as_deref(), limit);
            (
                Arc::clone(&log.signal),
                picked,
                gap,
                i64::try_from(log.seq).unwrap_or(i64::MAX),
            )
        };
        let notified = signal.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !picked.is_empty() || gap {
            let last = if picked.len() >= limit {
                picked
                    .last()
                    .and_then(|p| p.get("seq"))
                    .cloned()
                    .unwrap_or(json!(seq))
            } else {
                json!(seq)
            };
            return Ok(event_reply(
                &boot,
                &[
                    ("gap", json!(gap)),
                    ("last_seq", last),
                    ("events", Value::Array(picked)),
                ],
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(event_reply(
                &boot,
                &[
                    ("gap", json!(false)),
                    ("last_seq", json!(seq)),
                    ("events", json!([])),
                ],
            ));
        }
        // An event appended between the check and arming the wake-up replaced the signal.
        if i64::try_from(lock(event_log()).seq).unwrap_or(i64::MAX) != seq {
            continue;
        }
        let _ = tokio::time::timeout(deadline - now, notified).await;
    }
}

// --- History after a checkpoint ---

const HISTORY_BATCH_MAX: i64 = 100;

/// The chat type: private / group / supergroup, `None` for broadcast channels.
fn chat_kind(entity: &Entity) -> Option<&'static str> {
    match entity {
        Entity::User(_) => Some("private"),
        Entity::Chat(enums::Chat::Chat(_)) => Some("group"),
        Entity::Chat(enums::Chat::Channel(c)) => c.megagroup.then_some("supergroup"),
        Entity::Chat(_) => None,
    }
}

fn mentioned(msg: &tg_client::Message) -> bool {
    match &msg.raw {
        enums::Message::Message(m) => m.mentioned,
        enums::Message::Service(m) => m.mentioned,
        _ => false,
    }
}

/// The messages of one chat after a checkpoint, once access is checked.
struct History {
    chat_id: i64,
    chat_type: &'static str,
    fetched_ids: Vec<i32>,
    records: Vec<Value>,
    topics: Map<String, Value>,
    topic_limited: bool,
}

async fn fetch_history(
    app: &App,
    acc: &Account,
    target: &Target,
    entity: &Entity,
    after_id: Option<i64>,
    limit: i64,
) -> Result<History, tg_client::ResolveError> {
    use super::messages::read::{allowed_topics, entity_ref};
    use super::messages::render::{
        is_forum, keep_allowed_topics, message_to_dict, topic_thread, topics_for_messages,
    };
    let topics = allowed_topics(app, target, entity);
    let thread = topic_thread(entity, &topics);
    let cl = &acc.client;
    let fetched: Vec<tg_client::Message> = if let Some(after) = after_id {
        let params = tg_client::IterParams {
            limit: Some(limit),
            min_id: i32::try_from(after).unwrap_or(i32::MAX),
            reverse: true,
            reply_to: thread,
            ..tg_client::IterParams::default()
        };
        cl.iter_messages(Some(entity_ref(entity)), params)
            .await?
            .collect()
            .await?
            .into_iter()
            .filter(|m| i64::from(m.id()) > after)
            .collect()
    } else {
        let params = tg_client::IterParams {
            limit: Some(limit),
            reply_to: thread,
            ..tg_client::IterParams::default()
        };
        let mut v = cl
            .iter_messages(Some(entity_ref(entity)), params)
            .await?
            .collect()
            .await?;
        v.reverse();
        v
    };
    let fetched_ids: Vec<i32> = fetched.iter().map(tg_client::Message::id).collect();
    let messages = keep_allowed_topics(fetched, &topics);
    let kind = chat_kind(entity).unwrap_or("channel");
    let chat_id = entity.marked_id().unwrap_or_default();
    let forum = is_forum(entity);
    let records = messages
        .iter()
        .map(|m| {
            let mut rec = message_to_dict(m, Some(chat_id), forum);
            rec.insert("date".into(), json!(iso_utc(m.date())));
            rec.insert("out".into(), json!(m.out()));
            rec.insert("mentioned".into(), json!(mentioned(m)));
            let addressed = kind != "channel" && !m.out() && (kind == "private" || mentioned(m));
            rec.insert("addressed".into(), json!(addressed));
            Value::Object(rec)
        })
        .collect();
    let topic_map = topics_for_messages(cl, entity, &messages).await;
    Ok(History {
        chat_id,
        chat_type: kind,
        fetched_ids,
        records,
        topics: topic_map,
        topic_limited: topics.is_some(),
    })
}

fn validation_error(tool: &str, message: Option<&str>) -> String {
    tg_core::errors::format_error(
        tool,
        &tg_core::errors::Failure::Validation,
        tg_core::errors::CodePrefix::Validation,
        message,
        |_, _| String::new(),
    )
    .text
}

async fn get_messages_after(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_messages_after";
    let app = ctx.state();
    let account = crate::app::account_arg(&args);
    let raw_chat = args.raw("chat_id").cloned().unwrap_or(Value::Null);
    let after_id = args.raw("after_id").and_then(Value::as_i64);
    let limit = args.raw("limit").and_then(Value::as_i64).unwrap_or(50);
    crate::app::with_account(app, account, true, |acc| {
        let raw_chat = raw_chat.clone();
        async move {
            let target = match super::messages::common::chat_arg(
                app,
                &acc,
                TOOL,
                "chat_id",
                &raw_chat,
                PolicyAction::Read,
            )
            .await
            {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
            if after_id.is_some_and(|a| a < 0) {
                return Ok(validation_error(
                    TOOL,
                    Some("after_id must not be negative."),
                ));
            }
            let entity = match resolve_entity(&acc, &target).await {
                Ok(e) => e,
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            if let Some(refusal) = super::messages::read::read_refusal(app, TOOL, &target, &entity)
            {
                return Ok(refusal);
            }
            let limit = limit.clamp(1, HISTORY_BATCH_MAX);
            let h = match fetch_history(app, &acc, &target, &entity, after_id, limit).await {
                Ok(h) => h,
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            let mut payload = Map::new();
            payload.insert("chat_id".into(), json!(h.chat_id));
            payload.insert("chat_type".into(), json!(h.chat_type));
            payload.insert(
                "has_more".into(),
                json!(i64::try_from(h.fetched_ids.len()).unwrap_or(i64::MAX) >= limit),
            );
            payload.insert("messages".into(), Value::Array(h.records));
            if !h.topics.is_empty() {
                payload.insert("topics".into(), Value::Object(h.topics));
            }
            if h.topic_limited
                && let Some(max) = h.fetched_ids.iter().max()
            {
                payload.insert("next_after_id".into(), json!(max));
            }
            Ok(dumps_value(&Value::Object(payload)))
        }
    })
    .await
}

/// Why the `get_messages_after_batch` arguments are invalid, if they are.
fn batch_validation_error(checkpoints: &Value, limit_per_chat: &Value) -> Option<&'static str> {
    let Some(items) = checkpoints.as_array().filter(|a| a.len() <= 20) else {
        return Some("checkpoints must contain at most 20 peers.");
    };
    if limit_per_chat.as_i64().is_none_or(|l| l < 1) {
        return Some("limit_per_chat must be a positive integer.");
    }
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let Some(obj) = item
            .as_object()
            .filter(|o| o.contains_key("chat_id") && o.contains_key("after_id"))
        else {
            return Some("Each checkpoint requires chat_id and after_id.");
        };
        let raw = &obj["chat_id"];
        if !(raw.is_i64() || raw.is_u64() || raw.is_string()) {
            return Some("chat_id must be an integer or string.");
        }
        let Some(after) = obj["after_id"].as_i64() else {
            return Some("after_id must be an integer.");
        };
        if after < 0 {
            return Some("after_id must not be negative.");
        }
        let key = match raw {
            Value::String(s) => {
                let normalized = tg_core::strconv::strip(s);
                match tg_core::strconv::parse_int(normalized) {
                    Some(i) => format!("id:{i}"),
                    None => format!(
                        "name:{}",
                        tg_core::strconv::casefold(normalized.trim_start_matches('@'))
                    ),
                }
            }
            other => format!("id:{other}"),
        };
        if !seen.insert(key) {
            return Some("Checkpoints must have non-negative IDs and unique chats.");
        }
    }
    None
}

fn checkpoint_target(app: &App, raw: &Value) -> Target {
    match raw {
        Value::String(s) => match tg_core::aliases::apply_alias(s, &app.load_aliases()) {
            Some(id) => Target::Alias {
                id,
                wording: s.clone(),
            },
            None => Target::Handle(s.clone()),
        },
        other => Target::Id(other.as_i64().unwrap_or_default()),
    }
}

async fn get_messages_after_batch(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_messages_after_batch";
    let app = ctx.state();
    let account = crate::app::account_arg(&args);
    let checkpoints = args.raw("checkpoints").cloned().unwrap_or(Value::Null);
    let limit_raw = args.raw("limit_per_chat").cloned().unwrap_or(json!(50));
    crate::app::with_account(app, account.clone(), false, |acc| {
        let checkpoints = checkpoints.clone();
        let limit_raw = limit_raw.clone();
        let account = account.clone();
        async move {
            if app.accounts.is_multi() && account.is_none() {
                return Ok("Error: 'account' is required for get_messages_after_batch in multi-account mode.".to_owned());
            }
            if batch_validation_error(&checkpoints, &limit_raw).is_some() {
                return Ok(validation_error(TOOL, None));
            }
            let limit = limit_raw.as_i64().unwrap_or(50).min(HISTORY_BATCH_MAX);
            let label = acc.label.clone();
            let mut results = Vec::new();
            let mut stopped = false;
            for item in checkpoints.as_array().map_or(&[][..], Vec::as_slice) {
                let raw_chat = item.get("chat_id").cloned().unwrap_or(Value::Null);
                let after = item.get("after_id").and_then(Value::as_i64).unwrap_or(0);
                let mut row = Map::new();
                row.insert("chat_id".into(), raw_chat.clone());
                row.insert("status".into(), json!("deferred"));
                row.insert("messages".into(), json!([]));
                row.insert("next_after_id".into(), json!(after));
                row.insert(
                    "error".into(),
                    json!("Not attempted because an earlier peer was deferred."),
                );
                row.insert("retryable".into(), json!(true));
                if stopped {
                    results.push(Value::Object(row));
                    continue;
                }
                let target = checkpoint_target(app, &raw_chat);
                let entity = match resolve_entity(&acc, &target).await {
                    Ok(e) => e,
                    Err(e) => {
                        fail_row(&mut row, &e, &mut stopped);
                        results.push(Value::Object(row));
                        continue;
                    }
                };
                if app.policy.has_chat_policy()
                    && !app.policy.is_allowed(
                        Some(target.ident()),
                        Some(&core_entity(&entity)),
                        PolicyAction::Read,
                    )
                {
                    // No public message here: the generic refusal text is shown.
                    let reply = tg_core::errors::format_error(
                        TOOL,
                        &tg_core::errors::Failure::AccessDenied { public_message: None },
                        tg_core::errors::CodePrefix::Auto,
                        None,
                        |_, _| String::new(),
                    )
                    .text;
                    row.insert("status".into(), json!("failed"));
                    row.insert("error".into(), json!(reply));
                    row.insert("retryable".into(), json!(false));
                    results.push(Value::Object(row));
                    continue;
                }
                let wait = {
                    let mut gate = lock(&app.floodgate);
                    if gate.enabled() {
                        gate.gate_mut()
                            .and_then(|g| g.try_acquire(&label, "history", 1, None).ok())
                            .unwrap_or(0.0)
                    } else {
                        0.0
                    }
                };
                if wait > 0.0 {
                    row.insert("error".into(), json!("Local history budget exhausted; retry later."));
                    row.insert("retry_after_seconds".into(), json!(wait));
                    stopped = true;
                    results.push(Value::Object(row));
                    continue;
                }
                match fetch_history(app, &acc, &target, &entity, Some(after), limit).await {
                    Ok(h) => {
                        let has_more = i64::try_from(h.fetched_ids.len()).unwrap_or(i64::MAX) >= limit;
                        let next = h.fetched_ids.iter().max().map_or(after, |m| i64::from(*m));
                        row.insert("status".into(), json!("ok"));
                        row.insert("messages".into(), Value::Array(h.records));
                        row.insert("next_after_id".into(), json!(next));
                        row.insert("has_more".into(), json!(has_more));
                    }
                    Err(e) => fail_row(&mut row, &e, &mut stopped),
                }
                results.push(Value::Object(row));
            }
            Ok(dumps_value(&json!({"results": results})))
        }
    })
    .await
}

fn fail_row(row: &mut Map<String, Value>, e: &tg_client::ResolveError, stopped: &mut bool) {
    row.insert("status".into(), json!("failed"));
    row.insert(
        "error".into(),
        json!(error_reply("get_messages_after_batch", e)),
    );
    row.insert("retryable".into(), json!(true));
    if let tg_core::errors::Failure::FloodWait { seconds } = crate::app::failure_of(e) {
        if let Some(s) = seconds {
            row.insert("retry_after_seconds".into(), json!(s));
        }
        *stopped = true;
    }
}

// --- Incoming feed ---

fn feed_file_path() -> PathBuf {
    if let Some(p) = env(FEED_FILE_ENV).filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    // XDG_STATE_HOME, else ~/.local/state (home from HOME or USERPROFILE), else LOCALAPPDATA.
    let base = tg_core::userdirs::state_base(env).unwrap_or_default();
    base.join("telegram-mcp").join("incoming_feed.jsonl")
}

fn feed_enabled(feed: &Feed) -> bool {
    feed.task.as_ref().is_some_and(|t| !t.is_finished())
}

/// Opens the feed file for appending with mode 0600 (the file holds contact metadata).
fn open_feed_append() -> std::io::Result<std::fs::File> {
    let path = feed_file_path();
    if env(FEED_FILE_ENV).is_none_or(|v| v.is_empty())
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        opts.mode(0o600);
        let file = opts.open(&path)?;
        let mode = file.metadata()?.permissions().mode() & 0o777;
        if mode != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        opts.open(&path)
    }
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

async fn feed_loop(app: Arc<App>, settle_ms: i64) {
    #[allow(clippy::cast_precision_loss)]
    let settle = Duration::try_from_secs_f64(settle_ms.max(0) as f64 / 1000.0).unwrap_or_default();
    loop {
        let notified = state().activity.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let (line, soonest) = {
            let pending = lock(&state().pending);
            let (settled, soonest) = scan_settled(&app, &pending, Instant::now(), settle, None);
            let line = settled.and_then(|cid| {
                pending.get(&cid).map(|rec| {
                    let mut m = burst_summary(cid, rec);
                    m.shift_remove("event");
                    m.insert("ts".into(), json!(round2(now_unix())));
                    (cid, dumps_value(&Value::Object(m)))
                })
            });
            (line, soonest)
        };
        if let Some((cid, line)) = line {
            let written = open_feed_append().and_then(|mut f| writeln!(f, "{line}"));
            if written.is_ok() {
                lock(&state().pending).shift_remove(&cid);
            } else {
                tracing::error!("Error in incoming feed loop");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            continue;
        }
        match soonest {
            Some(s) => tokio::time::sleep(s).await,
            None => notified.await,
        }
    }
}

fn start_feed(app: &Arc<App>, feed: &mut Feed, settle_ms: i64) {
    feed.settle_ms = settle_ms;
    feed.autostart_done = true;
    feed.task = Some(tokio::spawn(feed_loop(Arc::clone(app), settle_ms)));
}

fn shared_app(app: &App) -> Option<Arc<App>> {
    APP.get()
        .filter(|a| std::ptr::eq(Arc::as_ptr(a), app))
        .cloned()
}

static APP: OnceLock<Arc<App>> = OnceLock::new();

/// Keeps the shared state for the feed task; call once at start-up with the server's state.
pub fn install(app: &Arc<App>) {
    let _ = APP.set(Arc::clone(app));
    start_dispatch(app);
}

fn autostart_wanted() -> bool {
    tg_core::validate::parse_bool_env(env("TELEGRAM_EVENT_FEED").as_deref(), false)
}

/// Starts the incoming feed when `TELEGRAM_EVENT_FEED` asks for it and it is not running yet.
fn maybe_autostart_feed(app: &App) {
    let mut feed = lock(&state().feed);
    if feed.autostart_done || feed_enabled(&feed) || !autostart_wanted() {
        return;
    }
    if open_feed_append().is_err() {
        tracing::error!("Cannot create event feed file");
        return;
    }
    if let Some(app) = shared_app(app) {
        let settle = feed.settle_ms;
        start_feed(&app, &mut feed, settle);
    }
}

fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c));
    if safe {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn feed_state(feed: &Feed) -> Value {
    let path = feed_file_path();
    let quoted = shell_quote(&path.to_string_lossy());
    let enabled = feed_enabled(feed);
    json!({
        "enabled": enabled,
        "feed_file": path.to_string_lossy(),
        "settle_ms": feed.settle_ms,
        "watch_command": format!("tail -n 0 -F {quoted}"),
        "watch_command_for_one_chat": format!(
            "tail -n 0 -F {quoted} | grep --line-buffered '\"chat_id\": <ID>'"
        ),
        "autostart_pending": !feed.autostart_done && !enabled && autostart_wanted(),
    })
}

fn general_error(tool: &str) -> String {
    tg_core::errors::format_error(
        tool,
        &tg_core::errors::Failure::Other,
        tg_core::errors::CodePrefix::Auto,
        None,
        |_, _| String::new(),
    )
    .text
}

async fn enable_incoming_feed(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let tool = "enable_incoming_feed";
    let settle_ms = args
        .raw("settle_ms")
        .and_then(Value::as_i64)
        .unwrap_or(6000);
    if open_feed_append().is_err() {
        return Ok(general_error(tool));
    }
    let Some(app) = shared_app(ctx.state()) else {
        return Ok(general_error(tool));
    };
    let mut feed = lock(&state().feed);
    if feed_enabled(&feed) {
        if settle_ms == feed.settle_ms {
            return Ok(dumps_value(&feed_state(&feed)));
        }
        if let Some(t) = feed.task.take() {
            t.abort();
        }
    }
    start_feed(&app, &mut feed, settle_ms);
    Ok(dumps_value(&feed_state(&feed)))
}

async fn disable_incoming_feed(_ctx: ToolContext<App>, _args: Args) -> Result<String, ToolError> {
    let mut feed = lock(&state().feed);
    if !feed_enabled(&feed) {
        return Ok("Incoming feed is not enabled.".to_owned());
    }
    if let Some(t) = feed.task.take() {
        t.abort();
    }
    Ok("Incoming feed disabled.".to_owned())
}

async fn incoming_feed_status(_ctx: ToolContext<App>, _args: Args) -> Result<String, ToolError> {
    Ok(dumps_value(&feed_state(&lock(&state().feed))))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]

    use super::*;

    #[test]
    fn waits_are_bounded() {
        assert_eq!(bounded_wait(10.0, 50.0), Duration::from_secs(10));
        assert_eq!(bounded_wait(1e300, 50.0), Duration::from_secs(50));
        assert_eq!(bounded_wait(f64::INFINITY, 50.0), Duration::from_secs(50));
        assert_eq!(bounded_wait(f64::NAN, 50.0), Duration::ZERO);
        assert_eq!(bounded_wait(-3.0, 50.0), Duration::ZERO);
        assert_eq!(bounded_wait(5.0, -1.0), Duration::ZERO);
        let ceiling = Duration::try_from_secs_f64(event_wait_ceiling()).unwrap();
        let before = Instant::now();
        let deadline = wait_deadline(1e18);
        assert!(deadline <= Instant::now() + ceiling);
        assert!(deadline >= before);
    }

    #[test]
    fn quoting_matches_shlex() {
        assert_eq!(shell_quote("/a/b.jsonl"), "/a/b.jsonl");
        assert_eq!(shell_quote("/a b/c"), "'/a b/c'");
        assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(shell_quote(""), "''");
    }

    fn app() -> App {
        App::from_env(crate::runtime::Accounts::default(), |_| None)
    }

    fn rec(seq: u64, chat_id: i64) -> EventRec {
        let mut fields = Map::new();
        fields.insert("account".into(), json!("main"));
        fields.insert("chat_id".into(), json!(chat_id));
        fields.insert("sender_name".into(), Value::Null);
        fields.insert("seq".into(), json!(seq));
        EventRec {
            seq,
            account: "main".into(),
            chat_id,
            chat: None,
            fields,
        }
    }

    fn log_with(seqs: &[(u64, i64)], last: u64) -> EventLog {
        EventLog {
            size: 3,
            ring: seqs.iter().map(|(s, c)| rec(*s, *c)).collect(),
            seq: last,
            boot: "b".into(),
            signal: Arc::new(Notify::new()),
        }
    }

    #[test]
    fn select_events_filters_and_reports_gaps() {
        let app = app();
        let log = log_with(&[(4, 10), (5, 20), (6, 10)], 6);
        let (picked, gap) = select_events(&app, &log, 4, None, None, 10);
        assert!(!gap);
        assert_eq!(picked.len(), 2);
        // Null fields and, with one account, `account` are left out.
        assert_eq!(dumps_value(&picked[0]), r#"{"chat_id": 20, "seq": 5}"#);
        let (picked, _) = select_events(&app, &log, 0, Some(10), None, 10);
        assert_eq!(picked.len(), 2);
        // Events 1..=3 fell out of the ring.
        let (_, gap) = select_events(&app, &log, 1, None, None, 10);
        assert!(gap);
        let (picked, gap) = select_events(&app, &log, 6, None, None, 10);
        assert!(picked.is_empty() && !gap);
        let (picked, _) = select_events(&app, &log, 0, None, None, 1);
        assert_eq!(picked.len(), 1);
    }

    fn header(msg: Option<i32>, top: Option<i32>, forum_topic: bool) -> enums::MessageReplyHeader {
        enums::MessageReplyHeader::MessageReplyHeader(Box::new(tl_api::types::MessageReplyHeader {
            reply_to_scheduled: false,
            forum_topic,
            quote: false,
            reply_to_ephemeral: false,
            reply_to_msg_id: msg,
            reply_to_peer_id: None,
            reply_from: None,
            reply_media: None,
            reply_to_top_id: top,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            todo_item_id: None,
            poll_option: None,
            quote_rich: None,
        }))
    }

    #[test]
    fn reply_and_topic_ids() {
        // A message that only sits in a topic is not a reply.
        assert_eq!(reply_id(Some(&header(Some(7), None, true))), None);
        assert_eq!(reply_id(Some(&header(Some(9), Some(7), true))), Some(9));
        assert_eq!(reply_id(Some(&header(Some(9), None, false))), Some(9));
        assert_eq!(reply_id(None), None);
        assert_eq!(topic_id(5, None, false, false), None);
        assert_eq!(topic_id(5, None, false, true), Some(1));
        assert_eq!(topic_id(5, None, true, true), Some(5));
        assert_eq!(
            topic_id(5, Some(&header(Some(9), Some(7), true)), false, true),
            Some(7)
        );
        assert_eq!(
            topic_id(5, Some(&header(Some(9), None, true)), false, true),
            Some(9)
        );
    }

    #[test]
    fn rounding() {
        assert!((round2(1.234_9) - 1.23).abs() < f64::EPSILON);
    }
}
