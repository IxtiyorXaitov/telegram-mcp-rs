//! Group and channel tools: creating, inviting, members, admin and ban rights, invite links
//! and the admin log.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use tg_client::entity::{input_channel_of, input_user_of};
use tg_client::{Entity, ResolveError, RpcError};
use tg_core::aliases::{AliasRef, Reference, alias_failure};
use tg_core::errors::{CodePrefix, Failure, format_error};
use tg_core::format::person_name;
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::{format_tool_result, sanitize_name};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use crate::app::{
    App, Target, account_arg, core_entity, failure_of, resolve_entity, validate_target,
    with_account,
};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("create_group", create_group)?;
    reg.register("invite_to_group", invite_to_group)?;
    reg.register("leave_chat", leave_chat)?;
    reg.register("get_participants", get_participants)?;
    reg.register("create_channel", create_channel)?;
    reg.register("upgrade_group_to_supergroup", upgrade_group_to_supergroup)?;
    reg.register("edit_chat_title", edit_chat_title)?;
    reg.register("edit_chat_about", edit_chat_about)?;
    reg.register("delete_chat_photo", delete_chat_photo)?;
    reg.register("edit_chat_photo", edit_chat_photo)?;
    reg.register("promote_admin", promote_admin)?;
    reg.register("demote_admin", demote_admin)?;
    reg.register("ban_user", ban_user)?;
    reg.register("unban_user", unban_user)?;
    reg.register("remove_user", remove_user)?;
    reg.register("set_default_chat_permissions", set_default_chat_permissions)?;
    reg.register("toggle_slow_mode", toggle_slow_mode)?;
    reg.register("edit_admin_rights", edit_admin_rights)?;
    reg.register("get_admins", get_admins)?;
    reg.register("get_member_admin_status", get_member_admin_status)?;
    reg.register("get_banned_users", get_banned_users)?;
    reg.register("get_invite_link", get_invite_link)?;
    reg.register("join_chat_by_link", join_chat_by_link)?;
    reg.register("export_chat_invite", export_chat_invite)?;
    reg.register("import_chat_invite", import_chat_invite)?;
    reg.register("get_recent_actions", get_recent_actions)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared helpers (also used by the folder tools).
// ---------------------------------------------------------------------------------------------

/// Why a tool body stopped.
#[derive(Debug)]
pub(crate) enum Fail {
    /// A resolution or request failure.
    Resolve(ResolveError),
    /// A saved or free-text reference did not resolve: the ask-the-user payload.
    Ask(String),
    /// Anything else (a bad argument type, a missing field, ...).
    Other,
}

impl From<ResolveError> for Fail {
    fn from(e: ResolveError) -> Self {
        Self::Resolve(e)
    }
}

impl From<tg_client::Error> for Fail {
    fn from(e: tg_client::Error) -> Self {
        Self::Resolve(ResolveError::Rpc(e))
    }
}

impl Fail {
    /// The Telegram error, if this is one.
    pub(crate) fn rpc(&self) -> Option<&RpcError> {
        match self {
            Self::Resolve(ResolveError::Rpc(e)) => e.rpc(),
            _ => None,
        }
    }

    /// Whether this is the Telegram RPC error of the given name.
    pub(crate) fn is(&self, class_name: &str) -> bool {
        self.rpc().is_some_and(|r| r.is(class_name))
    }

    /// Whether this is a flood wait (regular or premium).
    pub(crate) fn is_flood_wait(&self) -> bool {
        self.rpc()
            .is_some_and(|r| r.is("FloodWaitError") || r.is("FloodPremiumWaitError"))
    }

    /// The error text, naming the request that failed.
    pub(crate) fn text(&self, caused_by: &str) -> String {
        match self {
            Self::Resolve(ResolveError::Rpc(tg_client::Error::Rpc(r))) => r.display(caused_by),
            Self::Resolve(e) => e.to_string(),
            Self::Ask(p) => p.clone(),
            Self::Other => String::new(),
        }
    }

    fn failure(&self) -> Failure {
        match self {
            Self::Resolve(e) => failure_of(e),
            Self::Ask(p) => Failure::AliasNeedsUser(p.clone()),
            Self::Other => Failure::Other,
        }
    }
}

/// Logs a failure and formats the error reply with the given code prefix and user message.
pub(crate) fn fail_reply(
    tool: &str,
    fail: &Fail,
    prefix: CodePrefix,
    user_message: Option<&str>,
) -> String {
    if let Fail::Resolve(e) = fail {
        return crate::app::error_reply_full(tool, e, prefix, user_message);
    }
    format_error(tool, &fail.failure(), prefix, user_message, |_, _| {
        String::new()
    })
    .text
}

/// Logs a failure and formats the error reply.
pub(crate) fn reply(tool: &str, fail: &Fail) -> String {
    fail_reply(tool, fail, CodePrefix::Auto, None)
}

/// The generic error reply for a failure of the tool itself.
fn other_reply(tool: &str) -> String {
    reply(tool, &Fail::Other)
}

/// Validates one chat or user argument against the policy (read or write).
pub(crate) async fn check_arg(
    app: &App,
    acc: &Account,
    tool: &str,
    param: &str,
    value: &Value,
    readonly: bool,
) -> Result<Target, String> {
    let action = if readonly {
        PolicyAction::Read
    } else {
        PolicyAction::Write
    };
    validate_target(app, Some(acc), tool, param, value, action).await
}

/// The raw value of an argument.
pub(crate) fn raw(args: &Args, name: &str) -> Value {
    args.raw(name).cloned().unwrap_or(Value::Null)
}

/// What `alias_failure` sees for a validated target.
fn reference_of(target: &Target) -> (Option<AliasRef>, Reference<'_>) {
    match target {
        Target::Id(id) => (None, Reference::Id(*id)),
        Target::Alias { id, wording } => (
            Some(AliasRef {
                id: *id,
                wording: wording.clone(),
            }),
            Reference::Id(*id),
        ),
        Target::Handle(h) => (None, Reference::Text(h)),
    }
}

/// Turns a failed resolution of a free-text reference into the ask-the-user payload.
pub(crate) fn ask_or(app: &App, target: &Target, err: ResolveError) -> Fail {
    let peer_error = match &err {
        ResolveError::NotFound(_) => true,
        ResolveError::Rpc(tg_client::Error::Rpc(r)) => {
            tg_core::errors::is_peer_error(r.code, &r.message)
        }
        ResolveError::Rpc(_) | ResolveError::Denied(_) | ResolveError::AskUser(_) => false,
    };
    if !peer_error {
        return Fail::Resolve(err);
    }
    let (alias, identifier) = reference_of(target);
    let original = match (&alias, target) {
        (Some(a), _) => Reference::Alias(a),
        (None, Target::Handle(h)) => Reference::Text(h),
        (None, _) => identifier,
    };
    match alias_failure(original, identifier, &app.load_aliases(), app.fuzzy) {
        Some(ask) => Fail::Ask(ask.payload),
        None => Fail::Resolve(err),
    }
}

/// Resolves a target; on failure asks the user about the alias when one applies.
pub(crate) async fn resolve(app: &App, acc: &Account, target: &Target) -> Result<Entity, Fail> {
    resolve_entity(acc, target)
        .await
        .map_err(|e| ask_or(app, target, e))
}

/// The title of a chat or channel.
pub(crate) fn entity_title(e: &Entity) -> Option<&str> {
    match e {
        Entity::Chat(c) => chat_title(c),
        Entity::User(_) => None,
    }
}

fn chat_title(c: &enums::Chat) -> Option<&str> {
    match c {
        enums::Chat::Chat(c) => Some(&c.title),
        enums::Chat::Forbidden(c) => Some(&c.title),
        enums::Chat::Channel(c) => Some(&c.title),
        enums::Chat::ChannelForbidden(c) => Some(&c.title),
        _ => None,
    }
}

/// The class string of an entity shown in some error replies.
fn type_repr(e: &Entity) -> String {
    let name = match e {
        Entity::User(_) => "User",
        Entity::Chat(enums::Chat::Chat(_)) => "Chat",
        Entity::Chat(enums::Chat::Forbidden(_)) => "ChatForbidden",
        Entity::Chat(enums::Chat::Channel(_)) => "Channel",
        Entity::Chat(enums::Chat::ChannelForbidden(_)) => "ChannelForbidden",
        Entity::Chat(_) => "ChatEmpty",
    };
    format!("<class '{name}'>")
}

/// The channel or supergroup behind an entity.
fn as_channel(e: &Entity) -> Option<&types::Channel> {
    match e {
        Entity::Chat(enums::Chat::Channel(c)) => Some(c),
        _ => None,
    }
}

/// The bare id of a basic group.
fn basic_chat_id(e: &Entity) -> Option<i64> {
    match e {
        Entity::Chat(enums::Chat::Chat(c)) => Some(c.id),
        _ => None,
    }
}

/// The input channel of an entity; fails for anything that is not a channel.
fn input_channel(e: &Entity) -> Result<enums::InputChannel, Fail> {
    e.input_peer()
        .as_ref()
        .and_then(input_channel_of)
        .ok_or(Fail::Other)
}

/// The input user of an entity; fails for anything that is not a user.
fn input_user(e: &Entity) -> Result<enums::InputUser, Fail> {
    e.input_peer()
        .as_ref()
        .and_then(input_user_of)
        .ok_or(Fail::Other)
}

/// The input peer of an entity.
fn input_peer(e: &Entity) -> Result<enums::InputPeer, Fail> {
    e.input_peer().ok_or(Fail::Other)
}

fn marked(e: &Entity) -> i64 {
    e.marked_id().unwrap_or(0)
}

fn is_self(e: &Entity) -> bool {
    matches!(e, Entity::User(u) if u.is_self)
}

/// Whether a JSON value counts as set: not null, false, zero, or empty.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The validated argument as it appears in replies: a number or a string.
fn target_json(t: &Target) -> Value {
    match t {
        Target::Id(id) | Target::Alias { id, .. } => Value::from(*id),
        Target::Handle(h) => Value::from(h.as_str()),
    }
}

macro_rules! tool {
    ($name:ident, $body:ident, $readonly:expr) => {
        async fn $name(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
            let app = ctx.state();
            let args = &args;
            with_account(app, account_arg(args), $readonly, |acc| async move {
                $body(app, &acc, args).await
            })
            .await
        }
    };
}

/// Validates one argument or returns its refusal as the tool's reply.
macro_rules! arg {
    ($app:expr, $acc:expr, $tool:expr, $args:expr, $param:expr, $readonly:expr) => {
        match check_arg($app, $acc, $tool, $param, &raw($args, $param), $readonly).await {
            Ok(t) => t,
            Err(text) => return Ok(text),
        }
    };
}

/// Validates every item of a list argument.
async fn check_list(
    app: &App,
    acc: &Account,
    tool: &str,
    param: &str,
    args: &Args,
    readonly: bool,
) -> Result<Vec<Target>, String> {
    let items = match args.raw(param) {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in &items {
        out.push(check_arg(app, acc, tool, param, item, readonly).await?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Participants.
// ---------------------------------------------------------------------------------------------

const PARTICIPANTS_CHUNK: i64 = 200;

fn users_by_id(users: &[enums::User]) -> HashMap<i64, &types::User> {
    users
        .iter()
        .filter_map(|u| match u {
            enums::User::User(u) => Some((u.id, &**u)),
            _ => None,
        })
        .collect()
}

/// The members of a chat, up to `limit`, optionally filtered.
///
/// A basic group returns every member whatever the limit.
async fn iter_participants(
    acc: &Account,
    peer: &enums::InputPeer,
    filter: Option<enums::ChannelParticipantsFilter>,
    limit: Option<i64>,
) -> Result<Vec<types::User>, Fail> {
    let c = &acc.client;
    match peer {
        enums::InputPeer::Channel(_) | enums::InputPeer::ChannelFromMessage(_) => {
            let channel = input_channel_of(peer).ok_or(Fail::Other)?;
            let limit = limit.unwrap_or(i64::MAX);
            let filter = filter.unwrap_or_else(|| {
                enums::ChannelParticipantsFilter::ChannelParticipantsSearch(Box::new(
                    types::ChannelParticipantsSearch { q: String::new() },
                ))
            });
            let needs_total = match &filter {
                enums::ChannelParticipantsFilter::ChannelParticipantsRecent => false,
                enums::ChannelParticipantsFilter::ChannelParticipantsSearch(s) => !s.q.is_empty(),
                _ => true,
            };
            if needs_total {
                c.invoke(&functions::channels::GetParticipants {
                    channel: channel.clone(),
                    filter: enums::ChannelParticipantsFilter::ChannelParticipantsRecent,
                    offset: 0,
                    limit: 1,
                    hash: 0,
                })
                .await?;
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            let mut offset: i64 = 0;
            while i64::try_from(out.len()).unwrap_or(i64::MAX) < limit {
                if offset > limit {
                    break;
                }
                let chunk = (limit - offset).min(PARTICIPANTS_CHUNK);
                let res = c
                    .invoke(&functions::channels::GetParticipants {
                        channel: channel.clone(),
                        filter: filter.clone(),
                        offset: i32::try_from(offset).map_err(|_| Fail::Other)?,
                        limit: i32::try_from(chunk).map_err(|_| Fail::Other)?,
                        hash: 0,
                    })
                    .await?;
                let enums::channels::ChannelParticipants::ChannelParticipants(res) = res else {
                    return Err(Fail::Other);
                };
                if res.users.is_empty() {
                    break;
                }
                offset += i64::try_from(res.participants.len()).unwrap_or(0);
                let users = users_by_id(&res.users);
                let before = out.len();
                for p in &res.participants {
                    let user_id = match p {
                        enums::ChannelParticipant::Banned(b) => match &b.peer {
                            enums::Peer::User(u) => u.user_id,
                            _ => continue,
                        },
                        enums::ChannelParticipant::ChannelParticipant(p) => p.user_id,
                        enums::ChannelParticipant::ChannelParticipantSelf(p) => p.user_id,
                        enums::ChannelParticipant::Creator(p) => p.user_id,
                        enums::ChannelParticipant::Admin(p) => p.user_id,
                        _ => continue,
                    };
                    let Some(user) = users.get(&user_id) else {
                        continue;
                    };
                    if !seen.insert(user_id) {
                        continue;
                    }
                    out.push((*user).clone());
                }
                if out.len() == before {
                    break;
                }
            }
            out.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
            Ok(out)
        }
        enums::InputPeer::Chat(chat) => {
            let enums::messages::ChatFull::ChatFull(full) = c
                .invoke(&functions::messages::GetFullChat {
                    chat_id: chat.chat_id,
                })
                .await?
            else {
                return Err(Fail::Other);
            };
            let enums::ChatFull::ChatFull(info) = &full.full_chat else {
                return Ok(Vec::new());
            };
            let enums::ChatParticipants::ChatParticipants(parts) = &info.participants else {
                return Ok(Vec::new());
            };
            let users = users_by_id(&full.users);
            Ok(parts
                .participants
                .iter()
                .filter_map(|p| users.get(&chat_participant_user(p)).map(|u| (*u).clone()))
                .collect())
        }
        enums::InputPeer::Empty => Err(Fail::Other),
        _ => {
            if limit == Some(0) {
                return Ok(Vec::new());
            }
            match c.entity_of_input(peer).await? {
                Entity::User(u) => Ok(vec![*u]),
                Entity::Chat(_) => Ok(Vec::new()),
            }
        }
    }
}

fn chat_participant_user(p: &enums::ChatParticipant) -> i64 {
    match p {
        enums::ChatParticipant::ChatParticipant(p) => p.user_id,
        enums::ChatParticipant::Creator(p) => p.user_id,
        enums::ChatParticipant::Admin(p) => p.user_id,
        _ => 0,
    }
}

/// The record of a member: id, sanitized name and username.
fn participant_record(u: &types::User) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), Value::from(u.id));
    let name = person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted);
    m.insert("name".into(), Value::from(sanitize_name(&name)));
    if let Some(username) = u.username.as_deref().filter(|s| !s.is_empty()) {
        m.insert("username".into(), Value::from(sanitize_name(username)));
    }
    Value::Object(m)
}

/// The member lists `get_participants` can filter by.
const PARTICIPANT_FILTERS: [&str; 6] = ["recent", "admins", "bots", "kicked", "banned", "contacts"];

/// The `filter` and `query` of `get_participants`, checked.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ParticipantQuery {
    /// One of [`PARTICIPANT_FILTERS`].
    filter: Option<&'static str>,
    /// A non-empty name to search for.
    query: Option<String>,
}

impl ParticipantQuery {
    /// Checks the arguments; the filter is matched without regard to case.
    fn parse(filter: Option<&str>, query: Option<&str>) -> Result<Self, String> {
        let filter = match filter.map(str::trim).filter(|f| !f.is_empty()) {
            None => None,
            Some(f) => {
                let f = tg_core::strconv::lower(f);
                let Some(known) = PARTICIPANT_FILTERS.iter().find(|k| **k == f) else {
                    return Err(format!(
                        "Error: Unknown filter '{f}'. Use one of: {}.",
                        PARTICIPANT_FILTERS.join(", ")
                    ));
                };
                Some(*known)
            }
        };
        let query = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_owned);
        Ok(Self { filter, query })
    }

    /// Whether a filter or a query was given.
    fn is_set(&self) -> bool {
        self.filter.is_some() || self.query.is_some()
    }

    /// The query Telegram cannot apply to the filtered list (admins, bots).
    fn local_query(&self) -> Option<&str> {
        match self.filter {
            Some("admins" | "bots") => self.query.as_deref(),
            _ => None,
        }
    }

    /// The filter sent for a channel or supergroup; `None` lists every member.
    fn channel_filter(&self) -> Option<enums::ChannelParticipantsFilter> {
        use enums::ChannelParticipantsFilter as F;
        let q = self.query.clone().unwrap_or_default();
        Some(match self.filter {
            None if self.query.is_none() => return None,
            None | Some("recent") if self.query.is_some() => {
                F::ChannelParticipantsSearch(Box::new(types::ChannelParticipantsSearch { q }))
            }
            Some("admins") => F::ChannelParticipantsAdmins,
            Some("bots") => F::ChannelParticipantsBots,
            Some("kicked") => {
                F::ChannelParticipantsKicked(Box::new(types::ChannelParticipantsKicked { q }))
            }
            Some("banned") => {
                F::ChannelParticipantsBanned(Box::new(types::ChannelParticipantsBanned { q }))
            }
            Some("contacts") => {
                F::ChannelParticipantsContacts(Box::new(types::ChannelParticipantsContacts { q }))
            }
            _ => F::ChannelParticipantsRecent,
        })
    }

    /// Whether a basic group member is listed: basic groups have no ban lists, and the other
    /// filters are applied to the member list here.
    fn keeps_basic_member(&self, member: &enums::ChatParticipant, user: &types::User) -> bool {
        let kept = match self.filter {
            Some("admins") => !matches!(member, enums::ChatParticipant::ChatParticipant(_)),
            Some("bots") => user.bot,
            Some("contacts") => user.contact,
            Some("kicked" | "banned") => false,
            _ => true,
        };
        kept && self.query.as_deref().is_none_or(|q| name_matches(user, q))
    }
}

/// Whether a user's name or username contains `query` (case-insensitive).
fn name_matches(user: &types::User, query: &str) -> bool {
    let query = tg_core::strconv::lower(query);
    let name = person_name(user.first_name.as_deref(), user.last_name.as_deref(), false);
    tg_core::strconv::lower(&name).contains(&query)
        || user
            .username
            .as_deref()
            .is_some_and(|u| tg_core::strconv::lower(u).contains(query.trim_start_matches('@')))
}

/// The members of a basic group that a filter or query keeps.
async fn basic_group_members(
    acc: &Account,
    peer: &enums::InputPeer,
    wanted: &ParticipantQuery,
) -> Result<Vec<types::User>, Fail> {
    let enums::InputPeer::Chat(chat) = peer else {
        return Err(Fail::Other);
    };
    let enums::messages::ChatFull::ChatFull(full) = acc
        .client
        .invoke(&functions::messages::GetFullChat {
            chat_id: chat.chat_id,
        })
        .await?
    else {
        return Err(Fail::Other);
    };
    let enums::ChatFull::ChatFull(info) = &full.full_chat else {
        return Ok(Vec::new());
    };
    let enums::ChatParticipants::ChatParticipants(parts) = &info.participants else {
        return Ok(Vec::new());
    };
    let users = users_by_id(&full.users);
    Ok(parts
        .participants
        .iter()
        .filter_map(|p| {
            let user = users.get(&chat_participant_user(p))?;
            wanted.keeps_basic_member(p, user).then(|| (*user).clone())
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// create_group, invite_to_group, leave_chat.
// ---------------------------------------------------------------------------------------------

tool!(create_group, create_group_on, false);

async fn create_group_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "create_group";
    let targets = match check_list(app, acc, T, "user_ids", args, false).await {
        Ok(t) => t,
        Err(text) => return Ok(text),
    };
    let title: String = args.get("title")?;
    let mut users = Vec::new();
    for t in &targets {
        let Ok(user) = resolve(app, acc, t).await else {
            return Ok("Error: Could not find a requested user.".into());
        };
        users.push(user);
    }
    if users.is_empty() {
        return Ok("Error: No valid users provided".into());
    }
    let mut inputs = Vec::with_capacity(users.len());
    for u in &users {
        match input_user(u) {
            Ok(i) => inputs.push(i),
            Err(f) => return Ok(reply(T, &f)),
        }
    }
    let res = acc
        .client
        .invoke(&functions::messages::CreateChat {
            users: inputs,
            title: title.clone(),
            ttl_period: None,
        })
        .await;
    let invited = match res {
        Ok(enums::messages::InvitedUsers::InvitedUsers(r)) => Some(r),
        Ok(_) => None,
        Err(e) => {
            let fail = Fail::from(e);
            if fail.rpc().is_some_and(|r| r.message == "PEER_FLOOD") {
                return Ok(
                    "Error: Cannot create group due to Telegram limits. Try again later.".into(),
                );
            }
            return Ok(reply(T, &fail));
        }
    };
    let missing = invited.as_deref().map_or_else(Vec::new, missing_invitees);
    let not_added = if missing.is_empty() {
        String::new()
    } else {
        let ids: Vec<String> = missing.iter().map(ToString::to_string).collect();
        format!(
            " Not added, because their privacy settings do not allow it: {}. Send them the \
             invite link (get_invite_link) instead.",
            ids.join(", ")
        )
    };
    // The answer's updates carry the new chat.
    let created = invited.as_ref().and_then(|r| {
        let chats = match &r.updates {
            enums::Updates::Updates(u) => &u.chats,
            enums::Updates::Combined(u) => &u.chats,
            _ => return None,
        };
        chats.iter().find_map(|c| match c {
            enums::Chat::Chat(c) if c.title == title => Some(-c.id),
            _ => None,
        })
    });
    if let Some(id) = created {
        return Ok(format!("Group created with ID: {id}.{not_added}"));
    }
    // Otherwise look the new group up in the recent dialogs.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let params = tg_client::DialogParams {
        limit: Some(5),
        ..tg_client::DialogParams::default()
    };
    if let Ok(mut it) = acc.client.iter_dialogs(params).await {
        while let Ok(Some(d)) = it.next().await {
            if d.name() == title {
                return Ok(format!("Group created with ID: {}.{not_added}", d.id()));
            }
        }
    }
    Ok(format!(
        "Group created successfully. Please check your recent chats for '{}'.{not_added}",
        sanitize_name(&title)
    ))
}

fn missing_invitees(r: &types::messages::InvitedUsers) -> Vec<i64> {
    r.missing_invitees
        .iter()
        .filter_map(|m| match m {
            enums::MissingInvitee::MissingInvitee(m) => Some(m.user_id),
            _ => None,
        })
        .collect()
}

/// Users named by `MessageActionChatAddUser` service messages in the updates.
fn added_users(updates: &enums::Updates) -> (usize, bool) {
    let list = match updates {
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        _ => return (0, true),
    };
    let mut added = 0;
    for update in list {
        let message = match update {
            enums::Update::NewMessage(u) => &u.message,
            enums::Update::NewChannelMessage(u) => &u.message,
            enums::Update::EditMessage(u) => &u.message,
            enums::Update::EditChannelMessage(u) => &u.message,
            _ => continue,
        };
        if let enums::Message::Service(m) = message
            && let enums::MessageAction::ChatAddUser(a) = &m.action
        {
            added += a.users.len();
        }
    }
    (added, list.is_empty())
}

tool!(invite_to_group, invite_to_group_on, false);

async fn invite_to_group_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "invite_to_group";
    let group = arg!(app, acc, T, args, "group_id", false);
    let targets = match check_list(app, acc, T, "user_ids", args, false).await {
        Ok(t) => t,
        Err(text) => return Ok(text),
    };
    let entity = match resolve(app, acc, &group).await {
        Ok(e) => e,
        Err(f) => return Ok(reply(T, &f)),
    };
    let mut users = Vec::new();
    for t in &targets {
        match resolve(app, acc, t).await {
            Ok(u) => users.push(u),
            Err(Fail::Resolve(ResolveError::NotFound(_))) => {
                return Ok("Error: A requested user could not be found.".into());
            }
            Err(f) => return Ok(reply(T, &f)),
        }
    }
    let title = entity_title(&entity).unwrap_or_default().to_owned();
    let result = invite_users(acc, &entity, &users).await;
    let (invited, already, failures, missing) = match result {
        Ok(r) => r,
        Err(f) if as_channel(&entity).is_some() && f.is("UserNotMutualContactError") => {
            return Ok(
                "Error: Cannot invite users who are not mutual contacts. Please ensure \
                       the users are in your contacts and have added you back."
                    .into(),
            );
        }
        Err(f) if as_channel(&entity).is_some() && f.is("UserPrivacyRestrictedError") => {
            return Ok(
                "Error: One or more users have privacy settings that prevent you from adding \
                 them."
                    .into(),
            );
        }
        Err(f) => return Ok(reply(T, &f)),
    };
    let mut msg = format!(
        "Successfully invited {invited} users to {}",
        sanitize_name(&title)
    );
    if already > 0 {
        let _ = write!(msg, " ({already} already a participant)");
    }
    if !failures.is_empty() {
        let _ = write!(msg, " (failed: {})", failures.join("; "));
    }
    if !missing.is_empty() {
        let ids: Vec<String> = missing.iter().map(ToString::to_string).collect();
        let _ = write!(msg, " (not added: {})", ids.join(", "));
    }
    Ok(msg)
}

type InviteCounts = (usize, usize, Vec<String>, Vec<i64>);

async fn invite_users(
    acc: &Account,
    entity: &Entity,
    users: &[Entity],
) -> Result<InviteCounts, Fail> {
    let mut inputs = Vec::with_capacity(users.len());
    for u in users {
        inputs.push(input_user(u)?);
    }
    if as_channel(entity).is_some() {
        let enums::messages::InvitedUsers::InvitedUsers(r) = acc
            .client
            .invoke(&functions::channels::InviteToChannel {
                channel: input_channel(entity)?,
                users: inputs,
            })
            .await?
        else {
            return Err(Fail::Other);
        };
        let missing = missing_invitees(&r);
        let (added, no_updates) = added_users(&r.updates);
        let invited = if added > 0 || no_updates {
            added
        } else {
            users.len().saturating_sub(missing.len())
        };
        let already = users
            .len()
            .saturating_sub(invited)
            .saturating_sub(missing.len());
        return Ok((invited, already, Vec::new(), missing));
    }
    // A basic group (or anything else): one messages.addChatUser per user.
    let chat_id = entity.peer().map_or(0, |(_, id)| id);
    let (mut invited, mut already) = (0, 0);
    let mut failures = Vec::new();
    let mut missing = Vec::new();
    for (user, input) in users.iter().zip(inputs) {
        let res = acc
            .client
            .invoke(&functions::messages::AddChatUser {
                chat_id,
                user_id: input,
                fwd_limit: 100,
            })
            .await;
        match res {
            Ok(enums::messages::InvitedUsers::InvitedUsers(r)) => {
                let refused = missing_invitees(&r);
                if refused.is_empty() {
                    invited += 1;
                } else {
                    missing.extend(refused);
                }
            }
            Ok(_) => return Err(Fail::Other),
            Err(e) => {
                let f = Fail::from(e);
                if f.is("UserAlreadyParticipantError") {
                    already += 1;
                } else if let Some(r) = f.rpc().filter(|r| {
                    r.is("UserNotMutualContactError") || r.is("UserPrivacyRestrictedError")
                }) {
                    let id = match user {
                        Entity::User(u) => u.id,
                        Entity::Chat(_) => marked(user),
                    };
                    failures.push(format!("{id}: {}", r.class_name));
                } else {
                    return Err(f);
                }
            }
        }
    }
    Ok((invited, already, failures, missing))
}

tool!(leave_chat, leave_chat_on, false);

async fn leave_chat_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "leave_chat";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let entity = match resolve(app, acc, &chat).await {
        Ok(e) => e,
        Err(f) => {
            let text = tg_core::strconv::lower(&f.text(""));
            if text.contains("invalid") && text.contains("chat") {
                return Ok(other_reply(T));
            }
            return Ok(reply(T, &f));
        }
    };
    let name = sanitize_name(
        entity_title(&entity)
            .map_or_else(|| chat.to_string(), str::to_owned)
            .as_str(),
    );
    if as_channel(&entity).is_some() {
        let res = match input_channel(&entity) {
            Ok(channel) => acc
                .client
                .invoke(&functions::channels::LeaveChannel { channel })
                .await
                .map(|_| ())
                .map_err(Fail::from),
            Err(f) => Err(f),
        };
        return Ok(match res {
            Ok(()) => format!("Left channel/supergroup {name} (ID: {chat})."),
            Err(f) => reply(T, &f),
        });
    }
    if let Some(chat_id) = basic_chat_id(&entity) {
        let me = acc.client.get_me().await;
        let first = match me {
            Ok(Some(me)) => acc
                .client
                .invoke(&functions::messages::DeleteChatUser {
                    revoke_history: false,
                    chat_id,
                    user_id: enums::InputUser::InputUser(Box::new(types::InputUser {
                        user_id: me.id,
                        access_hash: me.access_hash.unwrap_or(0),
                    })),
                })
                .await
                .is_ok(),
            _ => false,
        };
        if first {
            return Ok(format!("Left basic group {name} (ID: {chat})."));
        }
        tracing::warn!("First leave attempt failed; trying alternative method");
        let second = acc
            .client
            .invoke(&functions::messages::DeleteChatUser {
                revoke_history: false,
                chat_id,
                user_id: enums::InputUser::InputUserSelf,
            })
            .await;
        return Ok(match second {
            Ok(_) => format!("Left basic group {name} (ID: {chat})."),
            Err(e) => reply(T, &Fail::from(e)),
        });
    }
    Ok(fail_reply(
        T,
        &Fail::Other,
        CodePrefix::Auto,
        Some("Error: chat_id must be a group or channel, not a user."),
    ))
}

// ---------------------------------------------------------------------------------------------
// get_participants.
// ---------------------------------------------------------------------------------------------

async fn get_participants(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        get_participants_on(app, &acc, args)
            .await
            .map_err(ToolError::Failed)
    })
    .await
}

async fn get_participants_on(app: &App, acc: &Account, args: &Args) -> Result<String, String> {
    const T: &str = "get_participants";
    let chat = check_arg(app, acc, T, "chat_id", &raw(args, "chat_id"), true).await?;
    let page: i64 = args.get("page").map_err(|e| e.to_string())?;
    let page_size: i64 = args.get("page_size").map_err(|e| e.to_string())?;
    if page < 1 || !(1..=1000).contains(&page_size) {
        let message = if page < 1 {
            "page must be at least 1."
        } else {
            "page_size must be between 1 and 1000 participants per request."
        };
        return Err(tg_core::errors::validation_refusal(T, message));
    }
    let filter: Option<String> = args.get("filter").map_err(|e| e.to_string())?;
    let query: Option<String> = args.get("query").map_err(|e| e.to_string())?;
    let wanted = ParticipantQuery::parse(filter.as_deref(), query.as_deref())
        .map_err(|m| tg_core::errors::validation_refusal(T, &m))?;
    let peer = if app.policy.blocklist_enabled() {
        resolve(app, acc, &chat).await.and_then(|e| input_peer(&e))
    } else {
        acc.client
            .get_input_entity(chat.peer_ref())
            .await
            .map_err(Fail::from)
    };
    let peer = peer.map_err(|f| reply(T, &f))?;
    let skip = (page - 1).saturating_mul(page_size);
    let limit = skip.saturating_add(page_size).saturating_add(1);
    let all = if wanted.is_set() && matches!(peer, enums::InputPeer::Chat(_)) {
        basic_group_members(acc, &peer, &wanted).await
    } else if let Some(q) = wanted.local_query() {
        // Telegram cannot search these lists by name: read them whole and match here.
        iter_participants(acc, &peer, wanted.channel_filter(), None)
            .await
            .map(|mut users| {
                users.retain(|u| name_matches(u, q));
                users
            })
    } else {
        iter_participants(acc, &peer, wanted.channel_filter(), Some(limit)).await
    }
    .map_err(|f| reply(T, &f))?;
    let skip = usize::try_from(skip).unwrap_or(usize::MAX);
    let size = usize::try_from(page_size).unwrap_or(usize::MAX);
    let rest: Vec<&types::User> = all.iter().skip(skip).collect();
    let has_more = rest.len() > size;
    let shown: Vec<Value> = rest
        .iter()
        .take(size)
        .map(|u| participant_record(u))
        .collect();
    if shown.is_empty() {
        return Ok(format_tool_result(Vec::new(), None));
    }
    let count = shown.len();
    let mut result = format_tool_result(shown, None);
    let _ = write!(result, "\n\nPage {page} (showing {count} participants)");
    if has_more {
        let _ = write!(result, " — more results available on page {}", page + 1);
    }
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// create_channel, upgrade_group_to_supergroup.
// ---------------------------------------------------------------------------------------------

tool!(create_channel, create_channel_on, false);

fn updates_chats(u: &enums::Updates) -> &[enums::Chat] {
    match u {
        enums::Updates::Updates(u) => &u.chats,
        enums::Updates::Combined(u) => &u.chats,
        _ => &[],
    }
}

fn chat_marked(c: &enums::Chat) -> i64 {
    Entity::Chat(c.clone()).marked_id().unwrap_or(match c {
        enums::Chat::Empty(c) => c.id,
        _ => 0,
    })
}

async fn create_channel_on(_app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "create_channel";
    let title: String = args.get("title")?;
    let about: String = args.get("about")?;
    let megagroup: bool = args.get("megagroup")?;
    let res = acc
        .client
        .invoke(&functions::channels::CreateChannel {
            broadcast: false,
            megagroup,
            for_import: false,
            forum: false,
            title: title.clone(),
            about,
            geo_point: None,
            address: None,
            ttl_period: None,
        })
        .await;
    Ok(match res {
        Ok(u) => match updates_chats(&u).first() {
            Some(chat) => format!(
                "Channel '{}' created with ID: {}",
                sanitize_name(&title),
                chat_marked(chat)
            ),
            None => other_reply(T),
        },
        Err(e) => reply(T, &Fail::from(e)),
    })
}

fn migrated_id(c: &enums::Chat) -> Option<i64> {
    match c {
        enums::Chat::Chat(c) => match &c.migrated_to {
            Some(enums::InputChannel::InputChannel(ch)) => Some(-1_000_000_000_000 - ch.channel_id),
            Some(enums::InputChannel::FromMessage(ch)) => Some(-1_000_000_000_000 - ch.channel_id),
            _ => None,
        },
        _ => None,
    }
}

tool!(upgrade_group_to_supergroup, upgrade_on, false);

async fn upgrade_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "upgrade_group_to_supergroup";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let res = upgrade(app, acc, &chat).await;
    Ok(match res {
        Ok(text) => text,
        Err(f) if f.is("ChatAdminRequiredError") => {
            "Error: only the group creator can upgrade it to a supergroup.".into()
        }
        Err(f) => reply(T, &f),
    })
}

async fn upgrade(app: &App, acc: &Account, chat: &Target) -> Result<String, Fail> {
    let entity = resolve(app, acc, chat).await?;
    if let Some(ch) = as_channel(&entity) {
        if ch.megagroup {
            return Ok(format!(
                "Chat {chat} is already a supergroup (ID: {}).",
                marked(&entity)
            ));
        }
        return Ok(format!(
            "Error: chat {chat} is a broadcast channel, not a basic group."
        ));
    }
    let (Some(chat_id), Entity::Chat(raw_chat)) = (basic_chat_id(&entity), &entity) else {
        return Ok(format!("Error: chat {chat} is not a basic group."));
    };
    let title = sanitize_name(entity_title(&entity).unwrap_or_default());
    if let Some(id) = migrated_id(raw_chat) {
        return Ok(format!(
            "Group '{title}' was already upgraded to supergroup with ID: {id}"
        ));
    }
    let res = acc
        .client
        .invoke(&functions::messages::MigrateChat { chat_id })
        .await?;
    let chats = updates_chats(&res);
    for c in chats {
        if let enums::Chat::Channel(_) = c {
            return Ok(format!(
                "Group '{title}' upgraded to supergroup with ID: {}",
                chat_marked(c)
            ));
        }
    }
    for c in chats {
        if let Some(id) = migrated_id(c) {
            return Ok(format!(
                "Group '{title}' upgraded to supergroup with ID: {id}"
            ));
        }
    }
    Ok(format!(
        "Group '{title}' upgraded to a supergroup, but Telegram did not return the new ID. \
         Call upgrade_group_to_supergroup again with {chat} to look it up."
    ))
}

// ---------------------------------------------------------------------------------------------
// edit_chat_title, edit_chat_about, delete_chat_photo.
// ---------------------------------------------------------------------------------------------

tool!(edit_chat_title, edit_chat_title_on, false);

async fn edit_chat_title_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "edit_chat_title";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let title: String = args.get("title")?;
    let res: Result<Option<()>, Fail> = async {
        let entity = resolve(app, acc, &chat).await?;
        if as_channel(&entity).is_some() {
            acc.client
                .invoke(&functions::channels::EditTitle {
                    channel: input_channel(&entity)?,
                    title: title.clone(),
                })
                .await?;
        } else if let Some(chat_id) = basic_chat_id(&entity) {
            acc.client
                .invoke(&functions::messages::EditChatTitle {
                    chat_id,
                    title: title.clone(),
                })
                .await?;
        } else {
            return Err(Fail::Ask(format!(
                "Error: Cannot edit title for this entity type ({}).",
                type_repr(&entity)
            )));
        }
        Ok(Some(()))
    }
    .await;
    Ok(match res {
        Ok(_) => format!("Chat {chat} title updated to '{}'.", sanitize_name(&title)),
        Err(Fail::Ask(text)) => text,
        Err(f) => reply(T, &f),
    })
}

tool!(edit_chat_about, edit_chat_about_on, false);

async fn edit_chat_about_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "edit_chat_about";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let about: String = args.get("about")?;
    let res: Result<(), Fail> = async {
        let entity = resolve(app, acc, &chat).await?;
        acc.client
            .invoke(&functions::messages::EditChatAbout {
                peer: input_peer(&entity)?,
                about,
            })
            .await?;
        Ok(())
    }
    .await;
    Ok(match res {
        Ok(()) => format!("Chat {chat} description updated."),
        Err(f) if f.is("ChatAboutNotModifiedError") => {
            format!("Chat {chat} description is already set to the requested value.")
        }
        Err(f) if f.is("ChatAboutTooLongError") => {
            "Error: description exceeds Telegram's 255 character limit.".into()
        }
        Err(f) if f.is("ChatAdminRequiredError") => {
            "Error: admin rights required to edit the chat description.".into()
        }
        Err(f) => reply(T, &f),
    })
}

tool!(delete_chat_photo, delete_chat_photo_on, false);

async fn delete_chat_photo_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "delete_chat_photo";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let res: Result<(), Fail> = async {
        let entity = resolve(app, acc, &chat).await?;
        if as_channel(&entity).is_some() {
            acc.client
                .invoke(&functions::channels::EditPhoto {
                    channel: input_channel(&entity)?,
                    photo: enums::InputChatPhoto::Empty,
                })
                .await?;
        } else if let Some(chat_id) = basic_chat_id(&entity) {
            acc.client
                .invoke(&functions::messages::EditChatPhoto {
                    chat_id,
                    photo: enums::InputChatPhoto::Empty,
                })
                .await?;
        } else {
            return Err(Fail::Ask(format!(
                "Error: Cannot delete photo for this entity type ({}).",
                type_repr(&entity)
            )));
        }
        Ok(())
    }
    .await;
    Ok(match res {
        Ok(()) => format!("Chat {chat} photo deleted."),
        Err(Fail::Ask(text)) => text,
        Err(f) => reply(T, &f),
    })
}

async fn edit_chat_photo(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const T: &str = "edit_chat_photo";
    let app = ctx.state();
    let args = &args;
    let ctx = &ctx;
    with_account(app, account_arg(args), false, |acc| async move {
        let chat = arg!(app, &acc, T, args, "chat_id", false);
        let file_path: String = args.get("file_path")?;
        let path = match super::media::files::readable(ctx, &file_path, T).await {
            Ok(p) => p,
            Err(reply) => return Ok(reply),
        };
        let res: Result<(), Fail> = async {
            let entity = resolve(app, &acc, &chat).await?;
            let basic = basic_chat_id(&entity);
            if as_channel(&entity).is_none() && basic.is_none() {
                return Err(Fail::Ask(format!(
                    "Error: Cannot edit photo for this entity type ({}).",
                    type_repr(&entity)
                )));
            }
            let up = super::media::transfer::upload_file(&acc.client, &path, None).await?;
            let photo = enums::InputChatPhoto::InputChatUploadedPhoto(Box::new(
                types::InputChatUploadedPhoto {
                    file: Some(up.file),
                    video: None,
                    video_start_ts: None,
                    video_emoji_markup: None,
                },
            ));
            if let Some(chat_id) = basic {
                acc.client
                    .invoke(&functions::messages::EditChatPhoto { chat_id, photo })
                    .await?;
            } else {
                acc.client
                    .invoke(&functions::channels::EditPhoto {
                        channel: input_channel(&entity)?,
                        photo,
                    })
                    .await?;
            }
            Ok(())
        }
        .await;
        Ok(match res {
            Ok(()) => format!("Chat {chat} photo updated from {}.", path.display()),
            Err(Fail::Ask(text)) => text,
            Err(f) => reply(T, &f),
        })
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Admin rights.
// ---------------------------------------------------------------------------------------------

/// Every right of `ChatAdminRights`, in schema order.
const ADMIN_RIGHTS: [&str; 19] = [
    "change_info",
    "post_messages",
    "edit_messages",
    "delete_messages",
    "ban_users",
    "invite_users",
    "pin_messages",
    "add_admins",
    "anonymous",
    "manage_call",
    "other",
    "manage_topics",
    "post_stories",
    "edit_stories",
    "delete_stories",
    "manage_direct_messages",
    "manage_ranks",
    "manage_linked_peers",
    "manage_welcome_messages",
];

/// The rights `edit_admin_rights` takes as parameters, in parameter order.
const RIGHT_PARAMS: [&str; 12] = [
    "change_info",
    "post_messages",
    "edit_messages",
    "delete_messages",
    "ban_users",
    "invite_users",
    "pin_messages",
    "add_admins",
    "anonymous",
    "manage_call",
    "manage_topics",
    "other",
];

/// Every admin right as an explicit bool.
fn rights_list(r: Option<&enums::ChatAdminRights>) -> Vec<(&'static str, bool)> {
    let v = r.and_then(|r| match r {
        enums::ChatAdminRights::ChatAdminRights(r) => Some([
            r.change_info,
            r.post_messages,
            r.edit_messages,
            r.delete_messages,
            r.ban_users,
            r.invite_users,
            r.pin_messages,
            r.add_admins,
            r.anonymous,
            r.manage_call,
            r.other,
            r.manage_topics,
            r.post_stories,
            r.edit_stories,
            r.delete_stories,
            r.manage_direct_messages,
            r.manage_ranks,
            r.manage_linked_peers,
            r.manage_welcome_messages,
        ]),
        _ => None,
    });
    let v = v.unwrap_or([false; 19]);
    ADMIN_RIGHTS.into_iter().zip(v).collect()
}

/// Admin rights built from a lookup; rights not named are off.
fn admin_rights(get: impl Fn(&str) -> bool) -> enums::ChatAdminRights {
    enums::ChatAdminRights::ChatAdminRights(Box::new(types::ChatAdminRights {
        change_info: get("change_info"),
        post_messages: get("post_messages"),
        edit_messages: get("edit_messages"),
        delete_messages: get("delete_messages"),
        ban_users: get("ban_users"),
        invite_users: get("invite_users"),
        pin_messages: get("pin_messages"),
        add_admins: get("add_admins"),
        anonymous: get("anonymous"),
        manage_call: get("manage_call"),
        other: get("other"),
        manage_topics: get("manage_topics"),
        post_stories: get("post_stories"),
        edit_stories: get("edit_stories"),
        delete_stories: get("delete_stories"),
        manage_direct_messages: get("manage_direct_messages"),
        manage_ranks: get("manage_ranks"),
        manage_linked_peers: get("manage_linked_peers"),
        manage_welcome_messages: get("manage_welcome_messages"),
    }))
}

/// Banned rights built from a lookup; rights not named are off.
fn banned_rights(until_date: i32, get: impl Fn(&str) -> bool) -> enums::ChatBannedRights {
    enums::ChatBannedRights::ChatBannedRights(Box::new(types::ChatBannedRights {
        view_messages: get("view_messages"),
        send_messages: get("send_messages"),
        send_media: get("send_media"),
        send_stickers: get("send_stickers"),
        send_gifs: get("send_gifs"),
        send_games: get("send_games"),
        send_inline: get("send_inline"),
        embed_links: get("embed_links"),
        send_polls: get("send_polls"),
        change_info: get("change_info"),
        invite_users: get("invite_users"),
        pin_messages: get("pin_messages"),
        manage_topics: get("manage_topics"),
        send_photos: get("send_photos"),
        send_videos: get("send_videos"),
        send_roundvideos: get("send_roundvideos"),
        send_audios: get("send_audios"),
        send_voices: get("send_voices"),
        send_docs: get("send_docs"),
        send_plain: get("send_plain"),
        edit_rank: get("edit_rank"),
        send_reactions: get("send_reactions"),
        manage_linked_peers: get("manage_linked_peers"),
        until_date,
    }))
}

/// The restrictions `ban_user` sets and `unban_user` clears.
const MEMBER_BAN_RIGHTS: [&str; 12] = [
    "view_messages",
    "send_messages",
    "send_media",
    "send_stickers",
    "send_gifs",
    "send_games",
    "send_inline",
    "embed_links",
    "send_polls",
    "change_info",
    "invite_users",
    "pin_messages",
];

tool!(promote_admin, promote_admin_on, false);

async fn promote_admin_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "promote_admin";
    let group = arg!(app, acc, T, args, "group_id", false);
    let user_t = arg!(app, acc, T, args, "user_id", false);
    let rights = match args.raw("rights") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let res: Result<String, Fail> =
        async {
            let chat = resolve(app, acc, &group).await?;
            let user = resolve(app, acc, &user_t).await?;
            let title = sanitize_name(entity_title(&chat).unwrap_or_default());
            if let Some(chat_id) = basic_chat_id(&chat) {
                acc.client
                    .invoke(&functions::messages::EditChatAdmin {
                        chat_id,
                        user_id: input_user(&user)?,
                        is_admin: true,
                    })
                    .await?;
                return Ok(format!(
                    "Successfully promoted user {user_t} to admin in {title} (a basic group has \
                 one admin level, so rights were not applied)."
                ));
            }
            let defaults = |name: &str| {
                rights
                    .get(name)
                    .map_or(!matches!(name, "add_admins" | "anonymous"), truthy)
            };
            let set = admin_rights(|name| RIGHT_PARAMS.contains(&name) && defaults(name));
            let res = acc
                .client
                .invoke(&functions::channels::EditAdmin {
                    channel: input_channel(&chat)?,
                    user_id: input_user(&user)?,
                    admin_rights: set,
                    rank: Some("Admin".into()),
                })
                .await;
            match res {
                Ok(_) => Ok(format!(
                    "Successfully promoted user {user_t} to admin in {title}"
                )),
                Err(e) => {
                    let f = Fail::from(e);
                    if f.is("UserNotMutualContactError") {
                        Ok("Error: Cannot promote users who are not mutual contacts. Please ensure \
                        the user is in your contacts and has added you back."
                        .into())
                    } else {
                        Err(f)
                    }
                }
            }
        }
        .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

tool!(demote_admin, demote_admin_on, false);

async fn demote_admin_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "demote_admin";
    let group = arg!(app, acc, T, args, "group_id", false);
    let user_t = arg!(app, acc, T, args, "user_id", false);
    let res: Result<String, Fail> = async {
        let chat = resolve(app, acc, &group).await?;
        let user = resolve(app, acc, &user_t).await?;
        let title = sanitize_name(entity_title(&chat).unwrap_or_default());
        if let Some(chat_id) = basic_chat_id(&chat) {
            acc.client
                .invoke(&functions::messages::EditChatAdmin {
                    chat_id,
                    user_id: input_user(&user)?,
                    is_admin: false,
                })
                .await?;
            return Ok(format!(
                "Successfully demoted user {user_t} from admin in {title}"
            ));
        }
        let res = acc
            .client
            .invoke(&functions::channels::EditAdmin {
                channel: input_channel(&chat)?,
                user_id: input_user(&user)?,
                admin_rights: admin_rights(|_| false),
                rank: Some(String::new()),
            })
            .await;
        match res {
            Ok(_) => Ok(format!(
                "Successfully demoted user {user_t} from admin in {title}"
            )),
            Err(e) => {
                let f = Fail::from(e);
                if f.is("UserNotMutualContactError") {
                    Ok(
                        "Error: Cannot modify admin status of users who are not mutual contacts. \
                        Please ensure the user is in your contacts and has added you back."
                            .into(),
                    )
                } else {
                    Err(f)
                }
            }
        }
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

const BASIC_GROUP_NO_BANS: &str = "Error: chat_id is a basic group, which has no ban list. Use \
                                   remove_user to remove a member, or convert the group to a \
                                   supergroup first.";

tool!(ban_user, ban_user_on, false);

async fn ban_user_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    ban_or_unban(app, acc, args, true).await
}

tool!(unban_user, unban_user_on, false);

async fn unban_user_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    ban_or_unban(app, acc, args, false).await
}

async fn ban_or_unban(
    app: &App,
    acc: &Account,
    args: &Args,
    ban: bool,
) -> Result<String, ToolError> {
    let tool = if ban { "ban_user" } else { "unban_user" };
    let chat_t = arg!(app, acc, tool, args, "chat_id", false);
    let user_t = arg!(app, acc, tool, args, "user_id", false);
    let res: Result<String, Fail> = async {
        let chat = resolve(app, acc, &chat_t).await?;
        if basic_chat_id(&chat).is_some() {
            return Ok(BASIC_GROUP_NO_BANS.to_owned());
        }
        let user = resolve(app, acc, &user_t).await?;
        let title = sanitize_name(entity_title(&chat).unwrap_or_default());
        let res = acc
            .client
            .invoke(&functions::channels::EditBanned {
                channel: input_channel(&chat)?,
                participant: input_peer(&user)?,
                banned_rights: banned_rights(0, |n| ban && MEMBER_BAN_RIGHTS.contains(&n)),
            })
            .await;
        match res {
            Ok(_) if ban => Ok(format!(
                "User {user_t} banned from chat {title} (ID: {chat_t})."
            )),
            Ok(_) => Ok(format!(
                "User {user_t} unbanned from chat {title} (ID: {chat_t})."
            )),
            Err(e) => {
                let f = Fail::from(e);
                if !f.is("UserNotMutualContactError") {
                    return Err(f);
                }
                Ok(if ban {
                    "Error: Cannot ban users who are not mutual contacts. Please ensure the \
                     user is in your contacts and has added you back."
                } else {
                    "Error: Cannot modify status of users who are not mutual contacts. Please \
                     ensure the user is in your contacts and has added you back."
                }
                .into())
            }
        }
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(tool, &f)))
}

// ---------------------------------------------------------------------------------------------
// remove_user.
// ---------------------------------------------------------------------------------------------

/// Pause between ejecting a supergroup member and clearing the ban again.
const REMOVE_USER_UNBAN_DELAY: Duration = Duration::from_millis(500);

/// Ban then unban. `Err((true, fail))` means the eject worked but the ban stayed.
async fn eject_and_clear(
    acc: Arc<Account>,
    channel: enums::InputChannel,
    peer: enums::InputPeer,
) -> Result<(), (bool, Fail)> {
    acc.client
        .invoke(&functions::channels::EditBanned {
            channel: channel.clone(),
            participant: peer.clone(),
            banned_rights: banned_rights(0, |n| n == "view_messages"),
        })
        .await
        .map_err(|e| (false, Fail::from(e)))?;
    tokio::time::sleep(REMOVE_USER_UNBAN_DELAY).await;
    acc.client
        .invoke(&functions::channels::EditBanned {
            channel,
            participant: peer,
            banned_rights: banned_rights(0, |_| false),
        })
        .await
        .map_err(|e| {
            tracing::warn!("remove_user: member ejected but the ban could not be cleared");
            (true, Fail::from(e))
        })?;
    Ok(())
}

fn ban_not_cleared_message(f: &Fail) -> String {
    let text = "Error: The user was ejected, but clearing the ban afterwards failed, so they \
                are currently BANNED from this chat. Call unban_user to lift the ban";
    if f.is_flood_wait() {
        let seconds = f.rpc().and_then(|r| r.value).unwrap_or(0);
        return format!(
            "{text} after waiting {seconds} seconds (Telegram rate limit; do NOT retry before \
             then)."
        );
    }
    format!("{text}.")
}

async fn remove_user(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), false, |acc| async move {
        remove_user_on(app, acc, args).await
    })
    .await
}

async fn remove_user_on(app: &App, acc: Arc<Account>, args: &Args) -> Result<String, ToolError> {
    const T: &str = "remove_user";
    let chat_t = arg!(app, &acc, T, args, "chat_id", false);
    let user_t = arg!(app, &acc, T, args, "user_id", false);
    let (chat, user) = match async {
        let chat = resolve(app, &acc, &chat_t).await?;
        let user = resolve(app, &acc, &user_t).await?;
        Ok::<_, Fail>((chat, user))
    }
    .await
    {
        Ok(v) => v,
        Err(f) => return Ok(reply(T, &f)),
    };
    if is_self(&user) {
        return Ok(
            "Error: remove_user cannot target the current account. Use leave_chat instead.".into(),
        );
    }
    let res: Result<Option<String>, (bool, Fail)> = async {
        let plain = |f: Fail| (false, f);
        if as_channel(&chat).is_some() {
            let channel = input_channel(&chat).map_err(plain)?;
            let peer = input_peer(&user).map_err(plain)?;
            let enums::channels::ChannelParticipant::ChannelParticipant(found) = acc
                .client
                .invoke(&functions::channels::GetParticipant {
                    channel: channel.clone(),
                    participant: peer.clone(),
                })
                .await
                .map_err(|e| plain(Fail::from(e)))?
            else {
                return Err(plain(Fail::Other));
            };
            match &found.participant {
                enums::ChannelParticipant::Left(_) => {
                    return Ok(Some("Error: The user is not a member of this chat.".into()));
                }
                enums::ChannelParticipant::Banned(b) if b.left => {
                    return Ok(Some(
                        "Error: The user is already banned from this chat. Use unban_user to \
                         let them back in."
                            .into(),
                    ));
                }
                _ => {}
            }
            // Runs to the end even if this call is cancelled, so the ban is never left behind.
            let task = tokio::spawn(eject_and_clear(Arc::clone(&acc), channel, peer));
            task.await.map_err(|_| plain(Fail::Other))??;
        } else if let Some(chat_id) = basic_chat_id(&chat) {
            acc.client
                .invoke(&functions::messages::DeleteChatUser {
                    revoke_history: false,
                    chat_id,
                    user_id: input_user(&user).map_err(plain)?,
                })
                .await
                .map_err(|e| plain(Fail::from(e)))?;
        } else {
            return Ok(Some(
                "Error: chat_id must be a group or channel, not a user.".into(),
            ));
        }
        Ok(None)
    }
    .await;
    let title = sanitize_name(entity_title(&chat).unwrap_or_default());
    Ok(match res {
        Ok(Some(text)) => text,
        Ok(None) => {
            format!("User {user_t} removed from chat {title} (ID: {chat_t}). No ban left in place.")
        }
        Err((true, f)) => {
            let message = ban_not_cleared_message(&f);
            fail_reply(T, &f, CodePrefix::Auto, Some(&message))
        }
        Err((false, f)) if f.is("UserNotParticipantError") => {
            "Error: The user is not a member of this chat.".into()
        }
        Err((false, f)) if f.is("ChatAdminRequiredError") => {
            "Error: admin rights required to remove members from this chat.".into()
        }
        Err((false, f)) if f.is("UserAdminInvalidError") => {
            "Error: Cannot remove this user - they are an admin. Demote them first \
             (demote_admin)."
                .into()
        }
        Err((false, f)) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// set_default_chat_permissions, toggle_slow_mode.
// ---------------------------------------------------------------------------------------------

tool!(set_default_chat_permissions, set_default_perms_on, false);

async fn set_default_perms_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "set_default_chat_permissions";
    const ALLOW: [&str; 11] = [
        "send_messages",
        "send_media",
        "send_stickers",
        "send_gifs",
        "send_games",
        "send_inline",
        "embed_links",
        "send_polls",
        "change_info",
        "invite_users",
        "pin_messages",
    ];
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let mut allowed = HashMap::new();
    for name in ALLOW {
        allowed.insert(name, args.get::<bool>(name)?);
    }
    let until: i64 = args.get("until_date")?;
    let Ok(until) = i32::try_from(until) else {
        return Ok(format!(
            "Error: until_date is out of range. Telegram accepts dates up to {}.",
            tg_core::time::isoformat_utc(tg_core::time::TL_DATE_MAX)
        ));
    };
    let res: Result<(), Fail> = async {
        let entity = resolve(app, acc, &chat).await?;
        let rights = banned_rights(until, |n| allowed.get(n).is_some_and(|allow| !allow));
        acc.client
            .invoke(&functions::messages::EditChatDefaultBannedRights {
                peer: input_peer(&entity)?,
                banned_rights: rights,
            })
            .await?;
        Ok(())
    }
    .await;
    Ok(match res {
        Ok(()) => format!("Default permissions for chat {chat} updated."),
        Err(f) if f.is("ChatAdminRequiredError") => {
            "Error: admin rights required to change default permissions.".into()
        }
        Err(f) if f.is("ChatNotModifiedError") => {
            format!("Chat {chat} default permissions unchanged (already matched).")
        }
        Err(f) => reply(T, &f),
    })
}

tool!(toggle_slow_mode, toggle_slow_mode_on, false);

async fn toggle_slow_mode_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "toggle_slow_mode";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let seconds: i64 = args.get("seconds")?;
    let res: Result<Option<String>, Fail> = async {
        let entity = resolve(app, acc, &chat).await?;
        if !as_channel(&entity).is_some_and(|c| c.megagroup) {
            return Ok(Some(
                "Error: slow mode is only supported for supergroups.".into(),
            ));
        }
        acc.client
            .invoke(&functions::channels::ToggleSlowMode {
                channel: input_channel(&entity)?,
                seconds: i32::try_from(seconds).map_err(|_| Fail::Other)?,
            })
            .await?;
        Ok(None)
    }
    .await;
    Ok(match res {
        Ok(Some(text)) => text,
        Ok(None) if seconds == 0 => format!("Slow mode disabled for chat {chat}."),
        Ok(None) => format!("Slow mode enabled for chat {chat} (interval: {seconds}s)."),
        Err(f) if f.is("ChatAdminRequiredError") => {
            "Error: admin rights required to toggle slow mode.".into()
        }
        Err(f) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// edit_admin_rights.
// ---------------------------------------------------------------------------------------------

/// A sanitized rank in quotes, or `none` for no rank.
fn rank_text(rank: &str) -> String {
    if rank.is_empty() {
        return "none".into();
    }
    let mut out = String::new();
    tl_api::pretty::str_repr(&sanitize_name(rank), &mut out);
    out
}

/// A summary of the rights turned on and off and of the rank change.
fn admin_rights_change(
    before: &[(&'static str, bool)],
    after: &[(&'static str, bool)],
    rank_before: &str,
    rank_after: Option<&str>,
) -> String {
    let was = |name: &str| before.iter().any(|(n, v)| *n == name && *v);
    let on: Vec<&str> = after
        .iter()
        .filter(|(n, v)| *v && !was(n))
        .map(|(n, _)| *n)
        .collect();
    let off: Vec<&str> = after
        .iter()
        .filter(|(n, v)| !*v && was(n))
        .map(|(n, _)| *n)
        .collect();
    let mut parts = Vec::new();
    if !on.is_empty() {
        parts.push(format!("Turned on: {}.", on.join(", ")));
    }
    if !off.is_empty() {
        parts.push(format!("Turned off: {}.", off.join(", ")));
    }
    if let Some(after) = rank_after
        && after != rank_before
    {
        parts.push(format!(
            "Rank: {} -> {}.",
            rank_text(rank_before),
            rank_text(after)
        ));
    }
    parts.join(" ")
}

fn not_creator_self(user_id: &Target) -> String {
    format!(
        "Error: {user_id} is your own account, and you are not this chat's creator. Telegram \
         lets only the creator change their own admin settings. Nothing was changed."
    )
}

/// The current admin rights and rank of a user, or the refusal text.
async fn admin_to_patch(
    acc: &Account,
    channel: &enums::InputChannel,
    user: &Entity,
    user_id: &Target,
    changes: &[(&'static str, bool)],
) -> Result<Result<(enums::ChatAdminRights, Option<String>), String>, Fail> {
    let me = is_self(user);
    let participant = if me {
        enums::InputPeer::InputPeerSelf
    } else {
        input_peer(user)?
    };
    let res = acc
        .client
        .invoke(&functions::channels::GetParticipant {
            channel: channel.clone(),
            participant,
        })
        .await;
    let found = match res {
        Ok(enums::channels::ChannelParticipant::ChannelParticipant(found)) => found,
        Ok(_) => return Err(Fail::Other),
        Err(e) => {
            let f = Fail::from(e);
            if f.is("UserNotParticipantError") {
                let who = if me {
                    "you are".to_owned()
                } else {
                    format!("{user_id} is")
                };
                return Ok(Err(format!(
                    "Error: {who} not in this chat, so there are no admin rights to patch. \
                     Nothing was changed."
                )));
            }
            return Err(f);
        }
    };
    match found.participant {
        enums::ChannelParticipant::Creator(c) if me => {
            let mut fixed: Vec<&str> = changes
                .iter()
                .map(|(n, _)| *n)
                .filter(|n| *n != "anonymous")
                .collect();
            fixed.sort_unstable();
            if !fixed.is_empty() {
                return Ok(Err(format!(
                    "Error: as the creator you hold every right; on your own account only \
                     anonymous and rank can be changed. Leave out {}. Nothing was changed.",
                    fixed.join(", ")
                )));
            }
            Ok(Ok((c.admin_rights, c.rank)))
        }
        _ if me => Ok(Err(not_creator_self(user_id))),
        enums::ChannelParticipant::Creator(_) => Ok(Err(format!(
            "Error: {user_id} is the chat's creator, whose admin settings only the creator can \
             change. Nothing was changed."
        ))),
        enums::ChannelParticipant::Admin(a) => {
            if a.is_self {
                return Ok(Err(not_creator_self(user_id)));
            }
            Ok(Ok((a.admin_rights, a.rank)))
        }
        _ => Ok(Err(format!(
            "Error: {user_id} is not an admin of this chat, so there are no rights to patch. \
             Promote them with promote_admin first. Nothing was changed."
        ))),
    }
}

/// Changes only the given admin rights and rank, keeping the others.
async fn patch_admin_rights(
    acc: &Account,
    chat: &Entity,
    user: &Entity,
    user_id: &Target,
    changes: &[(&'static str, bool)],
    rank: Option<&str>,
) -> Result<String, Fail> {
    if changes.is_empty() && rank.is_none() {
        return Ok(
            "Error: mode=\"patch\" changes only the rights and rank passed, and none were. Pass \
             at least one right (True or False) or rank."
                .into(),
        );
    }
    if as_channel(chat).is_none() {
        return Ok("Error: mode=\"patch\" works in supergroups and channels only.".into());
    }
    let channel = input_channel(chat)?;
    let (rights, rank_before) = match admin_to_patch(acc, &channel, user, user_id, changes).await? {
        Ok(v) => v,
        Err(text) => return Ok(text),
    };
    let before = rights_list(Some(&rights));
    let after: Vec<(&'static str, bool)> = before
        .iter()
        .map(|(n, v)| {
            let patched = changes.iter().find(|(c, _)| c == n).map(|(_, v)| *v);
            (*n, patched.unwrap_or(*v))
        })
        .collect();
    if !after.iter().any(|(_, v)| *v) {
        return Ok(
            "Error: the patch would turn off every right, which demotes the user; use \
             demote_admin for that. Nothing was changed."
                .into(),
        );
    }
    let rank_before = rank_before.unwrap_or_default();
    let diff = admin_rights_change(&before, &after, &rank_before, rank);
    let title = sanitize_name(entity_title(chat).unwrap_or_default());
    if diff.is_empty() {
        return Ok(format!(
            "Nothing to change for user {user_id} in {title}: the rights and rank passed are \
             already set. Nothing was sent."
        ));
    }
    acc.client
        .invoke(&functions::channels::EditAdmin {
            channel,
            user_id: input_user(user)?,
            admin_rights: admin_rights(|n| after.iter().any(|(a, v)| *a == n && *v)),
            rank: rank.map(str::to_owned),
        })
        .await?;
    Ok(format!(
        "Admin rights patched for user {user_id} in {title}. {diff}"
    ))
}

tool!(edit_admin_rights, edit_admin_rights_on, false);

async fn edit_admin_rights_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "edit_admin_rights";
    let chat_t = arg!(app, acc, T, args, "chat_id", false);
    let user_t = arg!(app, acc, T, args, "user_id", false);
    let rank: Option<String> = args.get("rank")?;
    let mode: String = args.get("mode")?;
    let mut flags = Vec::new();
    for name in RIGHT_PARAMS {
        flags.push((name, args.get::<Option<bool>>(name)?));
    }
    if mode != "replace" && mode != "patch" {
        let mut shown = String::new();
        tl_api::pretty::str_repr(&mode, &mut shown);
        return Ok(format!(
            "Error: unknown mode {shown}. Known modes: replace, patch."
        ));
    }
    let res: Result<String, Fail> = async {
        let entity = resolve(app, acc, &chat_t).await?;
        let user = resolve(app, acc, &user_t).await?;
        if mode == "patch" {
            let changes: Vec<(&'static str, bool)> = flags
                .iter()
                .filter_map(|(n, v)| v.map(|v| (*n, v)))
                .collect();
            return patch_admin_rights(acc, &entity, &user, &user_t, &changes, rank.as_deref())
                .await;
        }
        let set = admin_rights(|n| flags.iter().any(|(f, v)| *f == n && *v == Some(true)));
        acc.client
            .invoke(&functions::channels::EditAdmin {
                channel: input_channel(&entity)?,
                user_id: input_user(&user)?,
                admin_rights: set,
                rank: Some(rank.clone().unwrap_or_default()),
            })
            .await?;
        Ok(format!(
            "Admin rights updated for user {user_t} in chat {chat_t}."
        ))
    }
    .await;
    Ok(match res {
        Ok(text) => text,
        Err(f) if f.is("ChatAdminRequiredError") => {
            "Error: you need admin rights (with 'add_admins') to modify admin rights.".into()
        }
        Err(f) if f.is("UserAdminInvalidError") => "Error: cannot modify admin rights for this \
                                                    user (you may need to have promoted them \
                                                    originally)."
            .into(),
        Err(f) if f.is("RightForbiddenError") => "Error: some of the requested rights are not \
                                                  allowed for your account or for this chat."
            .into(),
        Err(f) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// get_admins, get_member_admin_status, get_banned_users.
// ---------------------------------------------------------------------------------------------

tool!(get_admins, get_admins_on, true);

async fn get_admins_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "get_admins";
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let res: Result<Vec<types::User>, Fail> = async {
        let entity = resolve(app, acc, &chat).await?;
        if let Some(chat_id) = basic_chat_id(&entity) {
            let enums::messages::ChatFull::ChatFull(full) = acc
                .client
                .invoke(&functions::messages::GetFullChat { chat_id })
                .await?
            else {
                return Err(Fail::Other);
            };
            let users = users_by_id(&full.users);
            let parts = match &full.full_chat {
                enums::ChatFull::ChatFull(info) => match &info.participants {
                    enums::ChatParticipants::ChatParticipants(p) => p.participants.as_slice(),
                    _ => &[],
                },
                _ => &[],
            };
            return Ok(parts
                .iter()
                .filter(|p| !matches!(p, enums::ChatParticipant::ChatParticipant(_)))
                .filter_map(|p| users.get(&chat_participant_user(p)).map(|u| (*u).clone()))
                .collect());
        }
        iter_participants(
            acc,
            &input_peer(&entity)?,
            Some(enums::ChannelParticipantsFilter::ChannelParticipantsAdmins),
            None,
        )
        .await
    }
    .await;
    Ok(match res {
        Ok(users) if users.is_empty() => "No admins found.".into(),
        Ok(users) => format_tool_result(users.iter().map(participant_record).collect(), None),
        Err(f) => reply(T, &f),
    })
}

/// The role of a channel participant (`creator`, `admin`, `banned`, `restricted`, ...).
fn participant_role(p: Option<&enums::ChannelParticipant>) -> &'static str {
    match p {
        Some(enums::ChannelParticipant::Creator(_)) => "creator",
        Some(enums::ChannelParticipant::Admin(_)) => "admin",
        None | Some(enums::ChannelParticipant::Left(_)) => "not-participant",
        Some(enums::ChannelParticipant::Banned(b)) => {
            let view = matches!(&b.banned_rights,
                enums::ChatBannedRights::ChatBannedRights(r) if r.view_messages);
            if view {
                "banned"
            } else if b.left {
                "not-participant"
            } else {
                "restricted"
            }
        }
        Some(_) => "member",
    }
}

tool!(get_member_admin_status, member_status_on, true);

async fn member_status_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "get_member_admin_status";
    let chat_t = arg!(app, acc, T, args, "chat_id", true);
    let user_t = arg!(app, acc, T, args, "user_id", true);
    let res: Result<String, Fail> = async {
        let chat = resolve(app, acc, &chat_t).await?;
        if as_channel(&chat).is_none() {
            return Ok(
                "Error: get_member_admin_status supports only supergroups and channels. \
                       Basic groups do not have per-admin rights."
                    .into(),
            );
        }
        let user = resolve(app, acc, &user_t).await?;
        let res = acc
            .client
            .invoke(&functions::channels::GetParticipant {
                channel: input_channel(&chat)?,
                participant: input_peer(&user)?,
            })
            .await;
        let participant = match res {
            Ok(enums::channels::ChannelParticipant::ChannelParticipant(found)) => {
                Some(found.participant)
            }
            Ok(_) => return Err(Fail::Other),
            Err(e) => {
                let f = Fail::from(e);
                if !f.is("UserNotParticipantError") {
                    return Err(f);
                }
                None
            }
        };
        let (rank, rights) = match &participant {
            Some(enums::ChannelParticipant::Creator(c)) => {
                (c.rank.as_deref(), Some(&c.admin_rights))
            }
            Some(enums::ChannelParticipant::Admin(a)) => (a.rank.as_deref(), Some(&a.admin_rights)),
            Some(enums::ChannelParticipant::Banned(b)) => (b.rank.as_deref(), None),
            Some(enums::ChannelParticipant::ChannelParticipant(p)) => (p.rank.as_deref(), None),
            Some(enums::ChannelParticipant::ChannelParticipantSelf(p)) => (p.rank.as_deref(), None),
            _ => (None, None),
        };
        let mut record = Map::new();
        record.insert("chat_id".into(), target_json(&chat_t));
        record.insert("user_id".into(), target_json(&user_t));
        record.insert(
            "role".into(),
            Value::from(participant_role(participant.as_ref())),
        );
        record.insert(
            "rank".into(),
            rank.filter(|r| !r.is_empty())
                .map_or(Value::Null, |r| Value::from(sanitize_name(r))),
        );
        let map: Map<String, Value> = rights_list(rights)
            .into_iter()
            .map(|(n, v)| (n.to_owned(), Value::from(v)))
            .collect();
        record.insert("admin_rights".into(), Value::Object(map));
        Ok(format_tool_result(vec![Value::Object(record)], None))
    }
    .await;
    Ok(match res {
        Ok(text) => text,
        Err(f) if f.is("ChatAdminRequiredError") => {
            "Error: you need admin rights in this chat to inspect its members.".into()
        }
        Err(f) => reply(T, &f),
    })
}

tool!(get_banned_users, get_banned_users_on, true);

async fn get_banned_users_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "get_banned_users";
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let res: Result<Option<Vec<types::User>>, Fail> = async {
        let entity = resolve(app, acc, &chat).await?;
        if basic_chat_id(&entity).is_some() {
            return Ok(None);
        }
        let filter = enums::ChannelParticipantsFilter::ChannelParticipantsKicked(Box::new(
            types::ChannelParticipantsKicked { q: String::new() },
        ));
        iter_participants(acc, &input_peer(&entity)?, Some(filter), None)
            .await
            .map(Some)
    }
    .await;
    Ok(match res {
        Ok(None) => "No banned users: a basic group has no ban list.".into(),
        Ok(Some(users)) if users.is_empty() => "No banned users found.".into(),
        Ok(Some(users)) => format_tool_result(users.iter().map(participant_record).collect(), None),
        Err(f) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// Invite links.
// ---------------------------------------------------------------------------------------------

/// The settings of a new or edited invite link.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InviteOptions {
    /// Unix time the link stops working; `Some(0)` removes the expiry of an edited link.
    pub(crate) expire_date: Option<i32>,
    /// How many people may join with it; `Some(0)` removes the limit of an edited link.
    pub(crate) usage_limit: Option<i32>,
    /// Whether joining needs an admin's approval.
    pub(crate) request_needed: Option<bool>,
    /// A label only admins see.
    pub(crate) title: Option<String>,
}

/// Telegram's cap on an invite link's usage limit.
const INVITE_USAGE_MAX: i64 = 99_999;

/// Telegram's cap on an invite link's title, in characters.
const INVITE_TITLE_MAX: usize = 32;

impl InviteOptions {
    /// Reads `expire_date`, `usage_limit`, `request_needed` and `title`. With `editing`, `0`
    /// (or `"never"`) clears the expiry or the usage limit; otherwise `0` means none.
    pub(crate) fn from_args(args: &Args, now: i64, editing: bool) -> Result<Self, String> {
        let expire = match super::when::when_arg(&raw(args, "expire_date"), now, "expire_date")? {
            None => None,
            Some(super::when::When::Never) => editing.then_some(0),
            Some(super::when::When::At(t)) => Some(
                i32::try_from(t)
                    .map_err(|_| "Error: expire_date is too far in the future.".to_owned())?,
            ),
        };
        let usage_limit = match raw(args, "usage_limit") {
            Value::Null => None,
            v => match v.as_i64() {
                Some(0) if editing => Some(0),
                Some(0) => None,
                Some(n) if (1..=INVITE_USAGE_MAX).contains(&n) => i32::try_from(n).ok(),
                _ => {
                    return Err(format!(
                        "Error: usage_limit must be between 1 and {INVITE_USAGE_MAX}{}.",
                        if editing {
                            " (0 removes the limit)"
                        } else {
                            ""
                        }
                    ));
                }
            },
        };
        // A new link needs no approval unless asked; an edit can also turn approval off.
        let request_needed = match raw(args, "request_needed") {
            Value::Bool(true) => Some(true),
            Value::Bool(false) if editing => Some(false),
            _ => None,
        };
        if request_needed == Some(true) && usage_limit.is_some_and(|n| n > 0) {
            return Err(
                "Error: usage_limit cannot be combined with request_needed: a link that needs \
                 approval has no usage limit."
                    .to_owned(),
            );
        }
        let title = match raw(args, "title") {
            Value::String(t) => {
                if t.chars().count() > INVITE_TITLE_MAX {
                    return Err(format!(
                        "Error: title must be at most {INVITE_TITLE_MAX} characters."
                    ));
                }
                Some(t)
            }
            _ => None,
        };
        Ok(Self {
            expire_date: expire,
            usage_limit,
            request_needed,
            title,
        })
    }

    /// Whether any setting was given.
    pub(crate) fn is_set(&self) -> bool {
        *self != Self::default()
    }

    /// The `messages.exportChatInvite` request for a new link with these settings.
    fn export_request(&self, peer: enums::InputPeer) -> functions::messages::ExportChatInvite {
        functions::messages::ExportChatInvite {
            legacy_revoke_permanent: false,
            request_needed: self.request_needed.unwrap_or(false),
            peer,
            expire_date: self.expire_date.filter(|t| *t != 0),
            usage_limit: self.usage_limit.filter(|n| *n != 0),
            title: self.title.clone().filter(|t| !t.is_empty()),
            subscription_pricing: None,
        }
    }

    /// The settings in words, for the reply after creating a link.
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(t) = self.expire_date.filter(|t| *t != 0) {
            parts.push(format!(
                "expires {}",
                tg_core::time::isoformat_utc(i64::from(t))
            ));
        }
        if let Some(n) = self.usage_limit.filter(|n| *n != 0) {
            parts.push(format!("usage limit {n}"));
        }
        if self.request_needed == Some(true) {
            parts.push("joining needs admin approval".to_owned());
        }
        if let Some(t) = self.title.as_deref().filter(|t| !t.is_empty()) {
            parts.push(format!("title '{}'", sanitize_name(t)));
        }
        parts.join(", ")
    }
}

/// `messages.exportChatInvite(peer).link`, with the given settings.
async fn export_invite_link(
    acc: &Account,
    entity: &Entity,
    options: &InviteOptions,
) -> Result<String, Fail> {
    let res = acc
        .client
        .invoke(&options.export_request(input_peer(entity)?))
        .await?;
    match res {
        enums::ExportedChatInvite::ChatInviteExported(e) => Ok(e.link),
        _ => Err(Fail::Other),
    }
}

/// The reply with a new link: the link, then its settings when any were given.
fn exported_link_reply(link: String, options: &InviteOptions) -> String {
    if options.is_set() {
        let summary = options.summary();
        if !summary.is_empty() {
            return format!("{link}\n({summary})");
        }
    }
    link
}

tool!(get_invite_link, get_invite_link_on, true);

async fn get_invite_link_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "get_invite_link";
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let options = match InviteOptions::from_args(args, super::when::now_unix(), false) {
        Ok(o) => o,
        Err(m) => return Ok(tg_core::errors::validation_refusal(T, &m)),
    };
    let entity = match resolve(app, acc, &chat).await {
        Ok(e) => e,
        Err(f) => return Ok(reply(T, &f)),
    };
    match export_invite_link(acc, &entity, &options).await {
        Ok(link) => return Ok(exported_link_reply(link, &options)),
        // With settings asked for, the reason matters more than a fallback.
        Err(f) if options.is_set() => return Ok(reply(T, &f)),
        Err(_) => {}
    }
    tracing::warn!("ExportChatInviteRequest failed; trying alternative method");
    Ok("Error: Could not retrieve invite link for this chat.".into())
}

tool!(export_chat_invite, export_chat_invite_on, true);

async fn export_chat_invite_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "export_chat_invite";
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let options = match InviteOptions::from_args(args, super::when::now_unix(), false) {
        Ok(o) => o,
        Err(m) => return Ok(tg_core::errors::validation_refusal(T, &m)),
    };
    let entity = match resolve(app, acc, &chat).await {
        Ok(e) => e,
        Err(f) => return Ok(reply(T, &f)),
    };
    Ok(match export_invite_link(acc, &entity, &options).await {
        Ok(link) => exported_link_reply(link, &options),
        Err(f) if options.is_set() => reply(T, &f),
        // There is no fallback here, so the generic error is reported.
        Err(_) => other_reply(T),
    })
}

/// Whether the chat an invite leads to is blocklisted.
fn invite_chat_blocked(app: &App, chat: &enums::Chat) -> bool {
    let core = core_entity(&Entity::Chat(chat.clone()));
    app.policy
        .is_blocked(Some(ChatIdent::Int(chat_marked(chat))), Some(&core))
}

/// The refusal for an invite that leads to a blocklisted chat (known before joining when the
/// user is already a member or the invite shows a preview).
fn blocked_invite_reply(tool: &str) -> String {
    tg_core::errors::privacy_refusal(tool, Some(tg_core::errors::ACCESS_DENIED_DEFAULT))
}

/// The reply after joining by invite (or finding the user already a member).
fn invite_chat_result(app: &App, chat: &enums::Chat, already_member: bool) -> String {
    if invite_chat_blocked(app, chat) {
        // Only reached after joining an invite that showed no chat beforehand: say nothing
        // more about a blocklisted chat.
        return if already_member {
            "Already a member of this chat."
        } else {
            "Joined chat via invite hash."
        }
        .into();
    }
    let title = sanitize_name(chat_title(chat).unwrap_or("Unknown Chat"));
    if already_member {
        format!("You are already a member of this chat: {title}")
    } else {
        format!("Successfully joined chat: {title}")
    }
}

/// The chat an invite already gives access to.
async fn check_chat_invite(
    acc: &Account,
    hash: &str,
    raise_on_flood_wait: bool,
) -> Result<Option<enums::Chat>, Fail> {
    let res = acc
        .client
        .invoke(&functions::messages::CheckChatInvite { hash: hash.into() })
        .await;
    match res {
        Ok(enums::ChatInvite::Already(a)) => Ok(Some(a.chat)),
        Ok(enums::ChatInvite::Peek(p)) => Ok(Some(p.chat)),
        Ok(_) => Ok(None),
        Err(e) => {
            let f = Fail::from(e);
            if raise_on_flood_wait && f.is_flood_wait() {
                return Err(f);
            }
            Ok(None)
        }
    }
}

/// Joins a chat by invite hash and builds the reply.
async fn join_invited_chat(app: &App, acc: &Account, hash: &str) -> Result<String, Fail> {
    let res = acc
        .client
        .invoke(&functions::messages::ImportChatInvite { hash: hash.into() })
        .await?;
    let chats = match &res {
        enums::messages::ChatInviteJoinResult::Ok(ok) => updates_chats(&ok.updates),
        _ => &[],
    };
    Ok(match chats.first() {
        Some(chat) => invite_chat_result(app, chat, false),
        None => "Joined chat via invite hash.".into(),
    })
}

tool!(join_chat_by_link, join_chat_by_link_on, false);

async fn join_chat_by_link_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "join_chat_by_link";
    let link: String = args.get("link")?;
    let hash = if link.contains('/') {
        let last = link.rsplit('/').next().unwrap_or_default();
        last.strip_prefix('+').unwrap_or(last).to_owned()
    } else {
        link.clone()
    };
    let mut caused_by = "messages.checkChatInvite";
    let res: Result<String, Fail> = async {
        if let Some(chat) = check_chat_invite(acc, &hash, true).await? {
            if invite_chat_blocked(app, &chat) {
                return Ok(blocked_invite_reply(T));
            }
            return Ok(invite_chat_result(app, &chat, true));
        }
        caused_by = "messages.importChatInvite";
        join_invited_chat(app, acc, &hash).await
    }
    .await;
    Ok(match res {
        Ok(text) => text,
        Err(f) => {
            let err = tg_core::strconv::lower(&f.text(caused_by));
            if err.contains("expired") {
                "Error: The invite hash has expired and is no longer valid.".into()
            } else if err.contains("invalid") {
                "Error: The invite hash is invalid or malformed.".into()
            } else if err.contains("already") && err.contains("participant") {
                "You are already a member of this chat.".into()
            } else {
                reply(T, &f)
            }
        }
    })
}

tool!(import_chat_invite, import_chat_invite_on, false);

async fn import_chat_invite_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "import_chat_invite";
    let raw_hash: String = args.get("hash")?;
    let hash = raw_hash.strip_prefix('+').unwrap_or(&raw_hash);
    if let Ok(Some(chat)) = check_chat_invite(acc, hash, false).await {
        if invite_chat_blocked(app, &chat) {
            return Ok(blocked_invite_reply(T));
        }
        return Ok(invite_chat_result(app, &chat, true));
    }
    Ok(match join_invited_chat(app, acc, hash).await {
        Ok(text) => text,
        Err(f) => {
            let err = tg_core::strconv::lower(&f.text("messages.importChatInvite"));
            if err.contains("expired") {
                "Error: The invite hash has expired and is no longer valid.".into()
            } else if err.contains("invalid") {
                "Error: The invite hash is invalid or malformed.".into()
            } else if err.contains("already") && err.contains("participant") {
                "You are already a member of this chat.".into()
            } else if err.contains("admin") {
                "Error: Cannot join this chat - requires admin approval.".into()
            } else if err.contains("too much") || err.contains("too many") {
                "Error: Cannot join this chat - it has reached maximum number of participants."
                    .into()
            } else {
                reply(T, &f)
            }
        }
    })
}

// ---------------------------------------------------------------------------------------------
// get_recent_actions.
// ---------------------------------------------------------------------------------------------

/// A reflected TL value as sanitized JSON: strings sanitized, dates in ISO format, objects
/// tagged with `_`.
fn to_json_text(v: &tl_api::pretty::PrettyValue) -> Value {
    use tg_core::sanitize::{sanitize, sanitize_bytes};
    use tl_api::pretty::PrettyValue;
    match v {
        PrettyValue::None | PrettyValue::Date(0) => Value::Null,
        PrettyValue::Bool(b) => Value::Bool(*b),
        PrettyValue::Int(i) => Value::from(*i),
        PrettyValue::BigInt(s) => s
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| s.parse::<u64>().map(Value::from))
            .unwrap_or_else(|_| Value::from(s.as_str())),
        PrettyValue::Float(f) => {
            serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number)
        }
        PrettyValue::Str(s) => Value::from(sanitize(s)),
        PrettyValue::Bytes(b) => Value::from(sanitize_bytes(b)),
        PrettyValue::Date(ts) => Value::from(tl_api::pretty::date_isoformat(*ts)),
        PrettyValue::List(items) => Value::Array(items.iter().map(to_json_text).collect()),
        PrettyValue::Object { name, fields } => {
            let mut m = Map::new();
            m.insert("_".into(), Value::from(*name));
            for (k, val) in fields {
                m.insert((*k).to_owned(), to_json_text(val));
            }
            Value::Object(m)
        }
    }
}

tool!(get_recent_actions, get_recent_actions_on, true);

async fn get_recent_actions_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    use tl_api::runtime::TlReflect as _;
    const T: &str = "get_recent_actions";
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let res: Result<String, Fail> = async {
        let peer = if app.policy.blocklist_enabled() {
            input_peer(&resolve(app, acc, &chat).await?)?
        } else {
            acc.client.get_input_entity(chat.peer_ref()).await?
        };
        let channel = input_channel_of(&peer).ok_or(Fail::Other)?;
        let enums::channels::AdminLogResults::AdminLogResults(r) = acc
            .client
            .invoke(&functions::channels::GetAdminLog {
                channel,
                q: String::new(),
                events_filter: None,
                admins: Some(Vec::new()),
                max_id: 0,
                min_id: 0,
                limit: 20,
            })
            .await?
        else {
            return Err(Fail::Other);
        };
        if r.events.is_empty() {
            return Ok("No recent admin actions found.".into());
        }
        let events: Vec<Value> = r
            .events
            .iter()
            .map(|e| to_json_text(&e.reflect()))
            .collect();
        tg_core::json::dumps_indent2(&Value::Array(events)).map_err(|_| Fail::Other)
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_users::{UserSpec, user};

    #[test]
    fn rights_diff_text() {
        let before = rights_list(None);
        let after: Vec<_> = before
            .iter()
            .map(|(n, v)| (*n, *v || *n == "ban_users"))
            .collect();
        assert_eq!(
            admin_rights_change(&before, &after, "", Some("Boss")),
            "Turned on: ban_users. Rank: none -> 'Boss'."
        );
        assert_eq!(admin_rights_change(&before, &before, "x", None), "");
        assert_eq!(
            admin_rights_change(&after, &before, "it's", Some("")),
            "Turned off: ban_users. Rank: \"it's\" -> none."
        );
    }

    #[test]
    fn roles() {
        assert_eq!(participant_role(None), "not-participant");
    }

    #[test]
    fn truthiness() {
        assert!(!truthy(&Value::from(0)));
        assert!(truthy(&Value::from("x")));
        assert!(!truthy(&Value::Null));
    }

    #[test]
    fn participant_filters() {
        use enums::ChannelParticipantsFilter as F;
        let q = |f: Option<&str>, q: Option<&str>| ParticipantQuery::parse(f, q).unwrap();
        assert_eq!(q(None, None).channel_filter(), None);
        assert!(!q(None, Some("  ")).is_set());
        assert_eq!(
            q(None, Some("ann")).channel_filter(),
            Some(F::ChannelParticipantsSearch(Box::new(
                types::ChannelParticipantsSearch { q: "ann".into() }
            )))
        );
        assert_eq!(
            q(Some("Recent"), Some("ann")).channel_filter(),
            q(None, Some("ann")).channel_filter()
        );
        assert_eq!(
            q(Some("recent"), None).channel_filter(),
            Some(F::ChannelParticipantsRecent)
        );
        assert_eq!(
            q(Some("admins"), None).channel_filter(),
            Some(F::ChannelParticipantsAdmins)
        );
        assert_eq!(
            q(Some("bots"), Some("x")).channel_filter(),
            Some(F::ChannelParticipantsBots)
        );
        assert_eq!(q(Some("bots"), Some("x")).local_query(), Some("x"));
        assert_eq!(q(Some("kicked"), Some("x")).local_query(), None);
        assert_eq!(
            q(Some("kicked"), Some("x")).channel_filter(),
            Some(F::ChannelParticipantsKicked(Box::new(
                types::ChannelParticipantsKicked { q: "x".into() }
            )))
        );
        assert_eq!(
            q(Some("banned"), None).channel_filter(),
            Some(F::ChannelParticipantsBanned(Box::new(
                types::ChannelParticipantsBanned { q: String::new() }
            )))
        );
        assert_eq!(
            q(Some("contacts"), None).channel_filter(),
            Some(F::ChannelParticipantsContacts(Box::new(
                types::ChannelParticipantsContacts { q: String::new() }
            )))
        );
        let err = ParticipantQuery::parse(Some("owners"), None).unwrap_err();
        assert!(err.starts_with("Error: Unknown filter 'owners'"), "{err}");
    }

    #[test]
    fn basic_group_member_filters() {
        let plain = enums::ChatParticipant::ChatParticipant(Box::new(types::ChatParticipant {
            user_id: 1,
            inviter_id: 2,
            date: 0,
            rank: None,
        }));
        let admin = enums::ChatParticipant::Admin(Box::new(types::ChatParticipantAdmin {
            user_id: 2,
            inviter_id: 2,
            date: 0,
            rank: None,
        }));
        let bot = UserSpec {
            id: 1,
            first_name: "Helper",
            username: Some("helper_bot"),
            bot: true,
            ..UserSpec::default()
        }
        .build();
        let ann = user(2, "Ann", None);
        let q = |f: Option<&str>, q: Option<&str>| ParticipantQuery::parse(f, q).unwrap();
        assert!(q(Some("bots"), None).keeps_basic_member(&plain, &bot));
        assert!(!q(Some("bots"), None).keeps_basic_member(&admin, &ann));
        assert!(q(Some("admins"), None).keeps_basic_member(&admin, &ann));
        assert!(!q(Some("admins"), None).keeps_basic_member(&plain, &bot));
        assert!(!q(Some("kicked"), None).keeps_basic_member(&plain, &bot));
        assert!(!q(Some("contacts"), None).keeps_basic_member(&plain, &bot));
        assert!(q(None, Some("@HELPER")).keeps_basic_member(&plain, &bot));
        assert!(q(Some("recent"), Some("an")).keeps_basic_member(&admin, &ann));
        assert!(!q(None, Some("zed")).keeps_basic_member(&admin, &ann));
    }

    fn args(v: Value) -> Args {
        match v {
            Value::Object(map) => Args::from_validated(map),
            _ => Args::default(),
        }
    }

    #[test]
    fn invite_link_settings() {
        let now = 1_700_000_000;
        let read = |v: Value, editing: bool| InviteOptions::from_args(&args(v), now, editing);
        let none = read(serde_json::json!({"request_needed": false}), false).unwrap();
        assert!(!none.is_set());
        let peer = enums::InputPeer::Chat(Box::new(types::InputPeerChat { chat_id: 5 }));
        assert_eq!(
            none.export_request(peer.clone()),
            functions::messages::ExportChatInvite {
                legacy_revoke_permanent: false,
                request_needed: false,
                peer: peer.clone(),
                expire_date: None,
                usage_limit: None,
                title: None,
                subscription_pricing: None,
            }
        );
        let set = read(
            serde_json::json!({"expire_date": "1d", "usage_limit": 10, "title": "Team"}),
            false,
        )
        .unwrap();
        let req = set.export_request(peer.clone());
        assert_eq!(req.expire_date, Some(1_700_086_400));
        assert_eq!(req.usage_limit, Some(10));
        assert_eq!(req.title.as_deref(), Some("Team"));
        assert!(!req.request_needed);
        assert_eq!(
            exported_link_reply("https://t.me/+x".into(), &set),
            "https://t.me/+x\n(expires 2023-11-15T22:13:20+00:00, usage limit 10, title 'Team')"
        );
        let approval = read(serde_json::json!({"request_needed": true}), false).unwrap();
        assert!(approval.export_request(peer).request_needed);
        assert!(
            read(
                serde_json::json!({"request_needed": true, "usage_limit": 5}),
                false
            )
            .unwrap_err()
            .contains("cannot be combined")
        );
        assert!(read(serde_json::json!({"usage_limit": 100_000}), false).is_err());
        assert!(read(serde_json::json!({"usage_limit": -1}), false).is_err());
        assert!(read(serde_json::json!({"title": "x".repeat(33)}), false).is_err());
        assert!(read(serde_json::json!({"expire_date": now - 10}), false).is_err());
        // Zero means "none" for a new link and "remove" for an edited one.
        assert!(
            !read(
                serde_json::json!({"usage_limit": 0, "expire_date": 0}),
                false
            )
            .unwrap()
            .is_set()
        );
        let cleared = read(
            serde_json::json!({"usage_limit": 0, "expire_date": "never"}),
            true,
        )
        .unwrap();
        assert_eq!(cleared.usage_limit, Some(0));
        assert_eq!(cleared.expire_date, Some(0));
    }
}
