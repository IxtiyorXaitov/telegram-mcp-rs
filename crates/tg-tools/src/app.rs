//! Shared state of the tools and the steps every tool goes through: picking the account
//! ([`with_account`]), checking chat arguments ([`validate_target`]), resolving peers
//! ([`resolve_entity`]) and formatting client errors ([`error_reply`]).

use std::future::Future;
use std::sync::Arc;

use serde_json::Value;
use tg_client::{Entity, PeerRef, ResolveError};
use tg_core::aliases::{AliasStore, Aliases, fuzzy_aliases_enabled};
use tg_core::errors::{CodePrefix, Failure, format_error};
use tg_core::ids::{Entity as CoreEntity, EntityKind};
use tg_core::policy::{
    ChatIdent, ChatPolicy, PolicyAction, blocked_message, is_blocklist_param, is_chat_param,
    topic_limited_tool_message,
};
use tg_core::validate::{IdCheck, IdValue, after_title_lookup, check_id, dialog_title_key};
use tg_mcp::ToolError;
use tl_api::enums;

use tg_core::floodgate::{Floodgate, floodgate_enabled_from_env};
use tg_mcp::{Args, ToolContext, ToolOutput, ToolRegistry};

use crate::runtime::{Account, Accounts};

/// Per-call state: the tool being run, the account label
/// the flood gate charges, and whether a real flood wait was reported during the call.
#[derive(Default)]
struct CallScope {
    tool: String,
    gate: Option<Arc<std::sync::Mutex<Floodgate>>>,
    label: Option<String>,
    flooded: std::cell::Cell<bool>,
    /// Chat and user arguments that went through `validate_target`.
    targets: std::cell::RefCell<Vec<Checked>>,
    /// The tool's shared state, for the checks `resolve_entity` makes.
    app: Option<Arc<App>>,
    /// Error replies built during the call; a result equal to one of them is an error.
    errors: std::cell::RefCell<Vec<String>>,
}

/// Records an error reply for the running call (the `tg_core` error observer).
pub(crate) fn record_error(text: &str) {
    let _ = CALL.try_with(|scope| scope.errors.borrow_mut().push(text.to_owned()));
}

/// Whether `text` is an error reply: one built during the running call, a tool's own
/// `Error: ...` refusal, or the flood gate holding the call back.
fn is_error_reply(text: &str) -> bool {
    text.starts_with("Error: ")
        || text.starts_with(tg_core::floodgate::RATE_LIMITED_PREFIX)
        || CALL
            .try_with(|scope| scope.errors.borrow().iter().any(|e| e == text))
            .unwrap_or(false)
}

fn lock(gate: &std::sync::Mutex<Floodgate>) -> std::sync::MutexGuard<'_, Floodgate> {
    gate.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

tokio::task_local! {
    static CALL: CallScope;
}

fn current_call() -> (String, Option<Arc<std::sync::Mutex<Floodgate>>>) {
    CALL.try_with(|c| (c.tool.clone(), c.gate.clone()))
        .unwrap_or_default()
}

/// A chat or user argument that went through `validate_target`, as `resolve_entity` checks it
/// again once resolved.
#[derive(Debug, Clone)]
struct Checked {
    target: Target,
    action: PolicyAction,
    /// A chat argument (the allowlist applies too), not only a user one (blocklist only).
    chat: bool,
}

fn current_app_and_targets() -> (Option<Arc<App>>, Vec<Checked>) {
    CALL.try_with(|c| (c.app.clone(), c.targets.borrow().clone()))
        .unwrap_or_default()
}

/// Runs `fut` with `label` as the account the flood gate charges; returns whether a flood
/// wait was reported meanwhile.
async fn charged<T>(label: Option<String>, fut: impl Future<Output = T>) -> (T, bool) {
    let (tool, gate) = current_call();
    let (app, targets) = current_app_and_targets();
    let scope = CallScope {
        tool,
        gate,
        label,
        app,
        targets: std::cell::RefCell::new(targets),
        ..CallScope::default()
    };
    let (out, flooded, errors) = CALL
        .scope(scope, async move {
            let out = fut.await;
            let (flooded, errors) = CALL.with(|c| (c.flooded.get(), c.errors.take()));
            (out, flooded, errors)
        })
        .await;
    // Error replies built for this account belong to the whole call.
    let _ = CALL.try_with(|c| c.errors.borrow_mut().extend(errors));
    (out, flooded)
}

/// The refusal for a call whose arguments name a blocklisted chat, checked on the arguments
/// as written (aliases followed) before the tool runs, so nothing reaches Telegram. A name that
/// only resolves to a blocklisted chat is caught later, by `validate_target` and
/// `resolve_entity`, still before the tool acts.
fn blocked_argument(app: &App, tool: &str, args: &Args) -> Option<String> {
    if !app.policy.blocklist_enabled() {
        return None;
    }
    let saved = app.load_aliases();
    for (name, value) in args.as_map() {
        if !is_blocklist_param(name) {
            continue;
        }
        let items: Vec<&Value> = match value {
            Value::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        for item in items {
            // The value as written, then the id a saved alias gives it.
            let (written, aliased) = match item {
                Value::Number(n) => (n.as_i64().map(Target::Id), None),
                Value::String(text) => {
                    let aliased = match check_id(&id_value(item).0, name, &saved, app.fuzzy) {
                        IdCheck::Alias(a) => Some(Target::Id(a.id)),
                        _ => None,
                    };
                    (Some(Target::Handle(text.clone())), aliased)
                }
                _ => (None, None),
            };
            for target in [written, aliased].into_iter().flatten() {
                if app.policy.is_blocked(Some(target.ident()), None) {
                    return Some(privacy_reply(tool, &blocked_message(&target)));
                }
            }
        }
    }
    None
}

/// Wraps every handler so it runs with the per-call state that `with_account` and
/// `error_reply` use for the flood gate.
#[must_use]
pub fn with_call_scope(reg: &ToolRegistry<App>) -> ToolRegistry<App> {
    tg_core::errors::observe_errors(record_error);
    let mut out = ToolRegistry::new();
    let names: Vec<String> = reg.names().map(str::to_owned).collect();
    for name in names {
        let Some(handler) = reg.get(&name) else {
            continue;
        };
        let tool = name.clone();
        let wrapped = move |ctx: ToolContext<App>, args: Args| {
            let handler = std::sync::Arc::clone(&handler);
            let tool_name = tool.clone();
            let scope = CallScope {
                tool: tool.clone(),
                gate: Some(Arc::clone(&ctx.state().floodgate)),
                app: Some(ctx.state_arc()),
                ..CallScope::default()
            };
            CALL.scope(scope, async move {
                if let Some(refusal) = blocked_argument(ctx.state(), &tool_name, &args) {
                    return Ok(ToolOutput::Error(refusal));
                }
                // Error replies are reported as errors (`isError`).
                match handler.call(ctx, args).await {
                    Ok(ToolOutput::Text(text)) if is_error_reply(&text) => {
                        Ok(ToolOutput::Error(text))
                    }
                    other => other,
                }
            })
        };
        if out.register(&name, wrapped).is_err() {
            tracing::error!(tool = %name, "tool registered twice");
        }
    }
    out
}

/// What every tool handler can reach.
pub struct App {
    /// Connected accounts.
    pub accounts: Accounts,
    /// Chat allowlist, blocklist and read-status list.
    pub policy: ChatPolicy,
    /// Where saved aliases live.
    pub aliases: AliasStore,
    /// `TELEGRAM_CONTACT_FUZZY`.
    pub fuzzy: bool,
    /// The local flood gate and circuit breaker (`TELEGRAM_FLOODGATE`).
    pub floodgate: Arc<std::sync::Mutex<Floodgate>>,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("accounts", &self.accounts)
            .finish_non_exhaustive()
    }
}

impl App {
    /// Builds the state from the environment.
    #[must_use]
    pub fn from_env(accounts: Accounts, get: impl Fn(&str) -> Option<String>) -> Self {
        let policy = ChatPolicy::new(
            get("TELEGRAM_ALLOWED_CHAT_IDS").as_deref(),
            get("TELEGRAM_BLOCKED_CHAT_IDS").as_deref(),
            get("TELEGRAM_READ_STATUS_CHAT_IDS").as_deref(),
        );
        // HOME, else USERPROFILE, else LOCALAPPDATA (Windows rarely sets HOME).
        let home = tg_core::userdirs::home_dir(&get).unwrap_or_default();
        let state_base = tg_core::userdirs::state_base(&get).map(|p| p.display().to_string());
        let aliases = AliasStore::from_env(
            get("TELEGRAM_ALIASES_FILE").as_deref(),
            state_base.as_deref(),
            &home,
            None,
        );
        let fuzzy = fuzzy_aliases_enabled(get("TELEGRAM_CONTACT_FUZZY").as_deref());
        let floodgate = Arc::new(std::sync::Mutex::new(Floodgate::new(
            floodgate_enabled_from_env(get("TELEGRAM_FLOODGATE").as_deref()),
        )));
        Self {
            accounts,
            policy,
            aliases,
            fuzzy,
            floodgate,
        }
    }

    /// The saved aliases (read on every call; never fails).
    #[must_use]
    pub fn load_aliases(&self) -> Aliases {
        self.aliases.load_lenient()
    }

    /// The account a tool call uses: the named one, or the only one when none is named.
    ///
    /// # Errors
    /// The missing or unknown account message.
    pub fn account(&self, account: Option<&str>) -> Result<Arc<Account>, String> {
        self.accounts.get(account)
    }
}

/// A chat or user argument after `validate_target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Integer id.
    Id(i64),
    /// An id that came from an alias or a dialog title; `wording` is what the user wrote.
    Alias {
        /// Resolved id.
        id: i64,
        /// The user's wording.
        wording: String,
    },
    /// Username, phone, link.
    Handle(String),
}

impl Target {
    /// The chat as the policy checks see it.
    #[must_use]
    pub fn ident(&self) -> ChatIdent<'_> {
        match self {
            Self::Id(id) | Self::Alias { id, .. } => ChatIdent::Int(*id),
            Self::Handle(h) => ChatIdent::Str(h),
        }
    }

    /// The reference handed to the client.
    #[must_use]
    pub fn peer_ref(&self) -> PeerRef<'_> {
        match self {
            Self::Id(id) | Self::Alias { id, .. } => PeerRef::Id(*id),
            Self::Handle(h) => PeerRef::Text(h),
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Id(id) | Self::Alias { id, .. } => write!(f, "{id}"),
            Self::Handle(h) => f.write_str(h),
        }
    }
}

/// The id value an argument holds, plus the text shown for a value that is neither an integer
/// nor a string.
fn id_value(v: &Value) -> (IdValue<'_>, Option<String>) {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                (IdValue::Int(tg_core::strconv::WideInt::from(i)), None)
            } else {
                let shown = n.to_string();
                match tg_core::strconv::parse_int(&shown) {
                    Some(int) => (IdValue::Int(int), None),
                    None => (IdValue::Other(""), Some(shown)),
                }
            }
        }
        Value::String(s) => (IdValue::Str(s), None),
        Value::Bool(b) => (
            IdValue::Other(""),
            Some(if *b { "True" } else { "False" }.into()),
        ),
        other => (IdValue::Other(""), Some(other.to_string())),
    }
}

fn validation_reply(tool: &str, message: &str) -> String {
    format_error(
        tool,
        &Failure::Validation,
        CodePrefix::Validation,
        Some(message),
        |_, _| String::new(),
    )
    .text
}

fn privacy_reply(tool: &str, message: &str) -> String {
    format_error(
        tool,
        &Failure::AccessDenied {
            public_message: Some(message.to_owned()),
        },
        CodePrefix::Category(tg_core::errors::ErrorCategory::Privacy),
        Some(message),
        |_, _| String::new(),
    )
    .text
}

/// The exact-title dialog lookup of `match_dialog_title`.
async fn match_dialog_title(account: &Account, reference: &str) -> Option<i64> {
    let key = dialog_title_key(reference);
    let Ok(mut it) = account
        .client
        .iter_dialogs(tg_client::DialogParams::default())
        .await
    else {
        return None;
    };
    let mut found = None;
    while let Ok(Some(d)) = it.next().await {
        if dialog_title_key(&d.name()) == key {
            if found.is_some() {
                return None;
            }
            found = Some(d.id());
        }
    }
    found
}

/// Checks one chat or user argument: parses it, resolves aliases and applies the chat policy
/// and topic limits. `Err` is the reply the tool returns instead of running.
///
/// # Errors
/// The validation or privacy message, already formatted.
pub async fn validate_target(
    app: &App,
    account: Option<&Account>,
    tool: &str,
    param: &str,
    value: &Value,
    action: PolicyAction,
) -> Result<Target, String> {
    let aliases = app.load_aliases();
    let (iv, shown) = id_value(value);
    let check = if let Some(shown) = shown {
        IdCheck::Invalid(format!(
            "Invalid {param}: {shown}. Type must be an integer or a string."
        ))
    } else {
        check_id(&iv, param, &aliases, app.fuzzy)
    };
    let check = match check {
        IdCheck::NeedsTitleLookup(text) => {
            let found = match account {
                Some(a) => match_dialog_title(a, &text).await,
                None => None,
            };
            after_title_lookup(&text, found, &aliases, app.fuzzy)
        }
        other => other,
    };
    let target = match check {
        IdCheck::Id(id) => Target::Id(id),
        IdCheck::Alias(a) => Target::Alias {
            id: a.id,
            wording: a.wording,
        },
        IdCheck::Handle(h) => Target::Handle(h),
        IdCheck::NeedsTitleLookup(_) => unreachable_title(),
        IdCheck::Invalid(msg) => return Err(validation_reply(tool, &msg)),
    };
    if is_blocklist_param(param) {
        let checked = Checked {
            target: target.clone(),
            action,
            chat: is_chat_param(param),
        };
        let _ = CALL.try_with(|c| c.targets.borrow_mut().push(checked));
    }
    if is_blocklist_param(param) && app.policy.is_blocked(Some(target.ident()), None) {
        return Err(privacy_reply(tool, &blocked_message(&target)));
    }
    if is_chat_param(param) && app.policy.has_chat_policy() {
        let mut err = None;
        if app.policy.allowlist_enabled()
            && !app.policy.is_allowed(Some(target.ident()), None, action)
        {
            let mut entity = None;
            if let (Target::Handle(h), Some(a)) = (&target, account)
                && let Ok(e) = a.client.get_entity(PeerRef::Text(h)).await
            {
                entity = Some(core_entity(&e));
            }
            err = app
                .policy
                .check_access(Some(target.ident()), entity.as_ref(), action);
        }
        if let Some(err) = err {
            return Err(privacy_reply(tool, &err));
        }
    }
    if is_chat_param(param)
        && !TOPIC_AWARE_TOOLS.contains(&tool)
        && let Some(topics) = topic_limit(app, account, &target).await
    {
        let err = topic_limited_tool_message(&target, &topics, tool);
        return Err(privacy_reply(tool, &err));
    }
    Ok(target)
}

/// Tools that keep to a chat's allowed forum topics themselves; every other tool is refused a chat limited to topics.
const TOPIC_AWARE_TOOLS: [&str; 14] = [
    "get_chat",
    "list_topics",
    "get_messages",
    "list_messages",
    "get_message_context",
    "search_messages",
    "get_history",
    "transcribe_voice",
    "get_media_info",
    "open_photo",
    "view_video",
    "inspect_document",
    "wait_for_events",
    "get_messages_after",
];

/// The forum topics the chat is limited to. A name is resolved
/// first, since the limit may be listed under the chat's id; a chat that does not resolve is
/// matched as written.
async fn topic_limit(
    app: &App,
    account: Option<&Account>,
    target: &Target,
) -> Option<std::collections::BTreeSet<tg_core::strconv::WideInt>> {
    let topics = app.policy.topics();
    if !topics.enabled() {
        return None;
    }
    if !matches!(target, Target::Handle(_)) && !topics.need_entity() {
        return app.policy.allowed_topics(Some(target.ident()), None);
    }
    let entity = match account {
        Some(acc) => resolve_entity(acc, target)
            .await
            .ok()
            .map(|e| core_entity(&e)),
        None => None,
    };
    app.policy
        .allowed_topics(Some(target.ident()), entity.as_ref())
}

const fn unreachable_title() -> Target {
    Target::Id(0)
}

/// Converts a client entity to what formatting and policy code reads.
#[must_use]
pub fn core_entity(e: &Entity) -> CoreEntity {
    match e {
        Entity::User(u) => CoreEntity {
            kind: EntityKind::User,
            id: u.id,
            first_name: u.first_name.clone(),
            last_name: u.last_name.clone(),
            username: u.username.clone(),
            phone: u.phone.clone(),
            deleted: u.deleted,
            ..CoreEntity::default()
        },
        Entity::Chat(c) => match c {
            enums::Chat::Chat(c) => CoreEntity::chat(c.id, &c.title),
            enums::Chat::Forbidden(c) => CoreEntity {
                kind: EntityKind::ChatForbidden,
                id: c.id,
                title: Some(c.title.clone()),
                ..CoreEntity::default()
            },
            enums::Chat::Empty(c) => CoreEntity {
                kind: EntityKind::ChatEmpty,
                id: c.id,
                ..CoreEntity::default()
            },
            enums::Chat::Channel(c) => CoreEntity {
                kind: EntityKind::Channel {
                    megagroup: c.megagroup,
                    broadcast: c.broadcast,
                },
                id: c.id,
                title: Some(c.title.clone()),
                username: c.username.clone(),
                ..CoreEntity::default()
            },
            enums::Chat::ChannelForbidden(c) => CoreEntity {
                kind: EntityKind::ChannelForbidden,
                id: c.id,
                title: Some(c.title.clone()),
                ..CoreEntity::default()
            },
            _ => CoreEntity::default(),
        },
    }
}

/// `get_entity_type`.
#[must_use]
pub fn entity_type(e: &Entity) -> &'static str {
    match e {
        Entity::User(_) => "User",
        Entity::Chat(enums::Chat::Chat(_)) => "Group (Basic)",
        Entity::Chat(enums::Chat::Channel(c)) => {
            if c.megagroup {
                "Supergroup"
            } else if c.broadcast {
                "Channel"
            } else {
                "Group"
            }
        }
        Entity::Chat(enums::Chat::Forbidden(_)) => "ChatForbidden",
        Entity::Chat(enums::Chat::Empty(_)) => "ChatEmpty",
        Entity::Chat(enums::Chat::ChannelForbidden(_)) => "ChannelForbidden",
        Entity::Chat(_) => "Chat",
    }
}

/// The marked ids a bare positive id may stand for: channel first, then basic group.
fn marked_candidates(id: i64) -> Vec<i64> {
    if id <= 0 {
        return Vec::new();
    }
    vec![-1_000_000_000_000 - id, -id]
}

/// The client lookup, a dialog warm-up on a cold cache, and the marked-id fallback.
async fn resolve_lookup(
    account: &Account,
    target: &Target,
    try_marked: bool,
) -> Result<Entity, ResolveError> {
    let c = &account.client;
    let first = match c.get_entity(target.peer_ref()).await {
        Err(ResolveError::NotFound(_)) => {
            if let Ok(mut it) = c.iter_dialogs(tg_client::DialogParams::default()).await {
                while let Ok(Some(_)) = it.next().await {}
            }
            c.get_entity(target.peer_ref()).await
        }
        other => other,
    };
    let err = match first {
        Ok(e) => return Ok(e),
        Err(e @ ResolveError::Rpc(_)) => return Err(e),
        Err(e) => e,
    };
    if let (Target::Id(id), true) = (target, try_marked) {
        let candidates = marked_candidates(*id);
        for m in &candidates {
            if let Ok(e) = c.get_entity(PeerRef::Id(*m)).await {
                return Ok(e);
            }
        }
        if !candidates.is_empty() {
            return Err(ResolveError::NotFound(format!(
                "Could not resolve entity for {id}, including marked variants [{}, {}]",
                candidates[0], candidates[1]
            )));
        }
    }
    Err(err)
}

/// `resolve_entity`: the client lookup, a dialog warm-up on a cold cache, and the marked-id
/// fallback for a bare positive id (not for an id from an alias). For a chat or user argument
/// that went through `validate_target` while a chat policy is set, the resolved peer is checked
/// again: a blocklisted chat is refused, reading and writing tools alike, and for a chat
/// argument under an allowlist the peer must be the allowed one.
///
/// # Errors
/// The last resolution error, or [`ResolveError::Denied`].
pub async fn resolve_entity(account: &Account, target: &Target) -> Result<Entity, ResolveError> {
    let (app, targets) = current_app_and_targets();
    match resolve_with_policy(account, target, app.as_ref(), &targets).await {
        Err(e) if is_peer_failure(&e) => match app.as_deref().and_then(|a| ask_user(a, target)) {
            Some(ask) => Err(ask),
            None => Err(e),
        },
        other => other,
    }
}

/// Whether a resolution failure means the reference names nothing (not found, or a peer
/// error from Telegram).
fn is_peer_failure(e: &ResolveError) -> bool {
    match e {
        ResolveError::NotFound(_) => true,
        ResolveError::Rpc(tg_client::Error::Rpc(r)) => {
            tg_core::errors::is_peer_error(r.code, &r.message)
        }
        _ => false,
    }
}

/// The ask-the-user payload for a saved nickname or free-text reference
/// that did not resolve.
fn ask_user(app: &App, target: &Target) -> Option<ResolveError> {
    use tg_core::aliases::{AliasRef, Reference, alias_failure};
    let alias;
    let (original, identifier) = match target {
        Target::Id(id) => (Reference::Id(*id), Reference::Id(*id)),
        Target::Alias { id, wording } => {
            alias = AliasRef {
                id: *id,
                wording: wording.clone(),
            };
            (Reference::Alias(&alias), Reference::Id(*id))
        }
        Target::Handle(h) => (Reference::Text(h), Reference::Text(h)),
    };
    alias_failure(original, identifier, &app.load_aliases(), app.fuzzy)
        .map(|ask| ResolveError::AskUser(ask.payload))
}

/// [`resolve_entity`] without the ask-the-user answer.
async fn resolve_with_policy(
    account: &Account,
    target: &Target,
    app: Option<&Arc<App>>,
    targets: &[Checked],
) -> Result<Entity, ResolveError> {
    let checked = app
        .as_ref()
        .filter(|a| a.policy.has_chat_policy())
        .and_then(|a| {
            let matching = targets
                .iter()
                .filter(|c| c.target.ident() == target.ident());
            // A reference given both as a chat and as a user is checked as a chat.
            matching
                .clone()
                .find(|c| c.chat)
                .or_else(|| matching.clone().next())
                .map(|c| (Arc::clone(a), c.action, c.chat))
        });
    let Some((app, action, chat)) = checked else {
        return resolve_lookup(account, target, true).await;
    };
    let policy = &app.policy;
    let allowlist_applies = chat && policy.allowlist_enabled();
    let entity = resolve_lookup(account, target, !allowlist_applies).await?;
    let resolved_id = entity.marked_id().unwrap_or_default();
    let core = core_entity(&entity);
    if policy.is_blocked(Some(ChatIdent::Int(resolved_id)), Some(&core))
        || policy.is_blocked(Some(target.ident()), None)
    {
        return Err(ResolveError::Denied(None));
    }
    if allowlist_applies {
        if let Target::Id(id) | Target::Alias { id, .. } = target
            && resolved_id != *id
        {
            return Err(ResolveError::Denied(Some(
                "Resolved Telegram peer does not match the allowed ID.".to_owned(),
            )));
        }
        if !policy.is_allowed(Some(ChatIdent::Int(resolved_id)), Some(&core), action) {
            return Err(ResolveError::Denied(Some(
                "Access to the resolved chat is restricted by TELEGRAM_ALLOWED_CHAT_IDS."
                    .to_owned(),
            )));
        }
    }
    Ok(entity)
}

/// The `Failure` a client error stands for.
#[must_use]
pub fn failure_of(e: &ResolveError) -> Failure {
    match e {
        ResolveError::Rpc(tg_client::Error::Rpc(rpc)) => {
            if rpc.message.starts_with("FLOOD_WAIT_")
                || rpc.message.starts_with("FLOOD_PREMIUM_WAIT_")
            {
                Failure::FloodWait {
                    seconds: rpc.value.map(u64::from),
                }
            } else {
                Failure::Rpc {
                    code: rpc.code,
                    message: rpc.message.clone(),
                }
            }
        }
        ResolveError::Rpc(tg_client::Error::Decode(_)) => Failure::SchemaDrift,
        ResolveError::Denied(message) => Failure::AccessDenied {
            public_message: message.clone(),
        },
        _ => Failure::Other,
    }
}

/// Feeds a reported flood wait to the gate and the breaker.
fn note_flood(tool: &str, seconds: Option<f64>) {
    let Some(seconds) = seconds else { return };
    let Ok((gate, label)) = CALL.try_with(|c| {
        c.flooded.set(true);
        (c.gate.clone(), c.label.clone())
    }) else {
        return;
    };
    if let Some(gate) = gate {
        lock(&gate).report_flood(tool, label.as_deref(), seconds, false);
    }
}

/// The error reply for a client failure, with the code prefix derived from the tool name.
#[must_use]
pub fn error_reply(tool: &str, e: &ResolveError) -> String {
    error_reply_full(tool, e, CodePrefix::Auto, None)
}

/// [`error_reply`] with a custom user message.
#[must_use]
pub fn error_reply_with(tool: &str, e: &ResolveError, message: &str) -> String {
    error_reply_full(tool, e, CodePrefix::Auto, Some(message))
}

/// The error reply with an explicit code prefix and optional user message. Every client failure
/// reply goes through here so that a flood wait reaches the flood gate whatever the prefix.
#[must_use]
pub fn error_reply_full(
    tool: &str,
    e: &ResolveError,
    prefix: CodePrefix,
    message: Option<&str>,
) -> String {
    if let ResolveError::AskUser(payload) = e {
        return payload.clone();
    }
    // A not-found error carries the text meant for the caller; a lost connection says so.
    let offline;
    let message = match (message, e) {
        (None, ResolveError::NotFound(text)) => Some(text.as_str()),
        (
            None,
            ResolveError::Rpc(
                c @ (tg_client::Error::Connect(_)
                | tg_client::Error::Closed(_)
                | tg_client::Error::Dropped),
            ),
        ) => {
            offline = format!(
                "Error: Telegram cannot be reached right now ({c}). The server keeps \
                 reconnecting; try again in a moment."
            );
            Some(offline.as_str())
        }
        (m, _) => m,
    };
    let reply = format_error(tool, &failure_of(e), prefix, message, |_, _| String::new());
    note_flood(tool, reply.flood_wait_seconds);
    reply.text
}

/// The account argument of a tool.
#[must_use]
pub fn account_arg(args: &tg_mcp::Args) -> Option<String> {
    args.raw("account")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Runs a tool on its account(s): one call for an explicit account or a single account; for
/// several accounts and no `account`, a read-only tool runs on each and the results are
/// labelled, a writing tool refuses.
///
/// # Errors
/// `ToolError` when every account of a fan-out failed with one.
pub async fn with_account<F, Fut>(
    app: &App,
    account: Option<String>,
    readonly: bool,
    f: F,
) -> Result<String, ToolError>
where
    F: Fn(Arc<Account>) -> Fut,
    Fut: Future<Output = Result<String, ToolError>>,
{
    let (tool, _) = current_call();
    let gate = &app.floodgate;
    let single = account.is_some() || !app.accounts.is_multi();
    if single {
        let label = match &account {
            Some(a) => Some(tg_core::account::canonical_account_label(a)),
            None => app.accounts.labels().first().cloned(),
        };
        if let Some(label) = &label
            && let Some(reply) = lock(gate).admit(&tool, label)
        {
            return Ok(reply);
        }
        let acc = app.account(account.as_deref()).map_err(ToolError::Failed)?;
        let (out, flooded) = charged(label.clone(), Box::pin(f(acc))).await;
        lock(gate).settle(&tool, label.as_deref(), flooded);
        return out;
    }
    if !readonly {
        return Ok(format!(
            "Error: 'account' is required. Available accounts: {}",
            app.accounts.labels().join(", ")
        ));
    }
    let runs = app.accounts.entries().into_iter().map(|(label, account)| {
        let admitted = match &account {
            Ok(_) => lock(gate).admit(&tool, &label),
            Err(_) => None,
        };
        let fut = match &account {
            Ok(a) if admitted.is_none() => Some(Box::pin(f(Arc::clone(a)))),
            _ => None,
        };
        let tool = tool.clone();
        async move {
            let Some(fut) = fut else {
                return match account {
                    // Not connected: this account's part of the answer is the reason.
                    Err(reason) => (label, reason, true),
                    Ok(_) => (label, admitted.unwrap_or_default(), false),
                };
            };
            let (out, flooded) = charged(Some(label.clone()), fut).await;
            lock(gate).settle(&tool, Some(&label), flooded);
            match out {
                Ok(text) => (label, text, false),
                Err(e) => (label, e.to_string(), true),
            }
        }
    });
    let results = futures::future::join_all(runs).await;
    let joined = results
        .iter()
        .map(|(label, text, _)| format!("[{label}]\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    if results.iter().all(|(_, _, failed)| *failed) {
        return Err(ToolError::Failed(joined));
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_count_as_error_replies() {
        assert!(is_error_reply("Error: chat 5 is not a basic group."));
        assert!(is_error_reply(&tg_core::floodgate::rate_limited_message(
            "send_message",
            3.0
        )));
        assert!(!is_error_reply("Message sent successfully. message_id=1"));
        assert!(!is_error_reply("No drafts found."));
    }

    #[tokio::test]
    async fn recorded_refusals_count_as_error_replies() {
        // File path refusals do not start with "Error: "; they are recorded instead.
        let text = "send_file cannot use files yet: no folders are shared with telegram-mcp.";
        let inside = CALL
            .scope(CallScope::default(), async {
                record_error(text);
                is_error_reply(text)
            })
            .await;
        assert!(inside);
        assert!(!is_error_reply(text));
    }

    /// An app with no account, the given blocklist and an empty alias file.
    fn blocked_app(dir: &tempfile::TempDir, blocked: &str) -> App {
        let aliases = dir.path().join("aliases.json");
        App::from_env(Accounts::default(), |k| match k {
            "TELEGRAM_BLOCKED_CHAT_IDS" => Some(blocked.to_owned()),
            "TELEGRAM_ALIASES_FILE" => Some(aliases.display().to_string()),
            "HOME" => Some(dir.path().display().to_string()),
            _ => None,
        })
    }

    fn args(v: Value) -> Args {
        match v {
            Value::Object(map) => Args::from_validated(map),
            _ => Args::default(),
        }
    }

    #[test]
    fn blocked_arguments_are_refused_before_the_tool_runs() {
        let dir = tempfile::tempdir().unwrap();
        let app = blocked_app(&dir, "-5, @bad, @spam_channel");
        let refused = |v: Value| blocked_argument(&app, "send_message", &args(v));
        let reply = refused(serde_json::json!({"chat_id": -5, "message": "hi"})).unwrap();
        assert!(reply.contains("TELEGRAM_BLOCKED_CHAT_IDS"), "{reply}");
        assert!(refused(serde_json::json!({"chat_id": "-5"})).is_some());
        assert!(refused(serde_json::json!({"chat_id": "@BAD"})).is_some());
        assert!(refused(serde_json::json!({"from_chat_id": 1, "to_chat_id": "bad"})).is_some());
        assert!(refused(serde_json::json!({"from_chat_id": -5, "to_chat_id": 1})).is_some());
        assert!(refused(serde_json::json!({"group_id": 7, "user_ids": [1, -5]})).is_some());
        assert!(refused(serde_json::json!({"chat_ids": ["@ok", "@bad"]})).is_some());
        assert!(refused(serde_json::json!({"chat_id": 1, "send_as": "@bad"})).is_some());
        assert!(refused(serde_json::json!({"chat_id": 1, "user_id": -5})).is_some());
        // A saved alias is followed.
        std::fs::write(dir.path().join("aliases.json"), r#"{"boss": {"id": -5}}"#).unwrap();
        let reply = refused(serde_json::json!({"chat_id": "boss"}));
        assert!(reply.is_some(), "alias not followed");
        // Other chats, and numbers that are not chats, pass.
        assert!(refused(serde_json::json!({"chat_id": 6, "message_id": -5})).is_none());
        assert!(refused(serde_json::json!({"chat_id": "@good", "message": "@bad"})).is_none());
        // Without a blocklist nothing is checked.
        let open = blocked_app(&dir, "");
        assert!(blocked_argument(&open, "t", &args(serde_json::json!({"chat_id": -5}))).is_none());
    }

    #[tokio::test]
    async fn validate_target_refuses_blocked_writes() {
        let dir = tempfile::tempdir().unwrap();
        let app = blocked_app(&dir, "-5, @bad, @spam_channel");
        for action in [PolicyAction::Read, PolicyAction::Write] {
            for value in [serde_json::json!(-5), serde_json::json!("@Spam_Channel")] {
                let err = validate_target(&app, None, "send_message", "chat_id", &value, action)
                    .await
                    .unwrap_err();
                assert!(err.contains("TELEGRAM_BLOCKED_CHAT_IDS"), "{err}");
            }
            let err = validate_target(
                &app,
                None,
                "invite_to_group",
                "user_ids",
                &serde_json::json!(-5),
                action,
            )
            .await
            .unwrap_err();
            assert!(err.contains("TELEGRAM_BLOCKED_CHAT_IDS"), "{err}");
        }
        let ok = validate_target(
            &app,
            None,
            "send_message",
            "chat_id",
            &serde_json::json!(6),
            PolicyAction::Write,
        )
        .await;
        assert_eq!(ok, Ok(Target::Id(6)));
    }

    #[tokio::test]
    async fn the_call_scope_stops_a_write_to_a_blocked_chat() {
        let dir = tempfile::tempdir().unwrap();
        let app = Arc::new(blocked_app(&dir, "-5"));
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut reg = ToolRegistry::<App>::new();
        let flag = Arc::clone(&ran);
        reg.register(
            "send_message",
            move |_ctx: ToolContext<App>, _args: Args| {
                let flag = Arc::clone(&flag);
                async move {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok::<_, ToolError>("Message sent".to_owned())
                }
            },
        )
        .unwrap();
        let wrapped = with_call_scope(&reg);
        let handler = wrapped.get("send_message").unwrap();
        let ctx = ToolContext::new(Arc::clone(&app), "send_message");
        let out = handler
            .call(ctx.clone(), args(serde_json::json!({"chat_id": -5})))
            .await
            .unwrap();
        assert!(
            matches!(&out, ToolOutput::Error(t) if t.contains("TELEGRAM_BLOCKED_CHAT_IDS")),
            "{out:?}"
        );
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        let out = handler
            .call(ctx, args(serde_json::json!({"chat_id": 6})))
            .await
            .unwrap();
        assert!(matches!(out, ToolOutput::Text(_)));
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn denied_resolution_reads_like_reference() {
        assert_eq!(
            error_reply("get_chat", &ResolveError::Denied(None)),
            "Access to chat is restricted by privacy policy (TELEGRAM_BLOCKED_CHAT_IDS)."
        );
        let msg = "Resolved Telegram peer does not match the allowed ID.";
        assert_eq!(
            error_reply("get_chat", &ResolveError::Denied(Some(msg.into()))),
            msg
        );
    }
}
