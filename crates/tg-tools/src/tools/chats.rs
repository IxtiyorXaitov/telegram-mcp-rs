//! Chat tools: listing and inspecting chats, usernames, muting, archiving, forum topics and
//! message links.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tg_client::entity::{input_channel_of, input_user_of};
use tg_client::{DialogParams, Entity, IterParams, PeerRef, ResolveError};
use tg_core::aliases::{AliasRef, Reference, alias_failure, apply_alias};
use tg_core::errors::{CodePrefix, Failure, format_error, is_peer_error, privacy_refusal};
use tg_core::format::{LinkEntity, LinkKind, format_entity, link_metadata_dict, person_name};
use tg_core::ids::{CHANNEL_MARK, Entity as CoreEntity, EntityKind};
use tg_core::json as jsonfmt;
use tg_core::policy::{ChatIdent, PolicyAction, topic_allowed};
use tg_core::sanitize::{
    DEFAULT_MAX_LENGTH, MESSAGE_BODY_MAX_LENGTH, format_tool_result, sanitize_name,
    sanitize_name_with, sanitize_user_content,
};
use tg_core::strconv::{self, WideInt};
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::runtime::TlReflect as _;
use tl_api::{enums, functions, pretty::PrettyValue, types};

use crate::app::{
    App, Target, account_arg, core_entity, error_reply, failure_of, resolve_entity,
    validate_target, with_account,
};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_chats", get_chats)?;
    reg.register("subscribe_public_channel", subscribe_public_channel)?;
    reg.register("list_topics", list_topics)?;
    reg.register("mark_topic_as_read", mark_topic_as_read)?;
    reg.register("list_forum_topic_icons", list_forum_topic_icons)?;
    reg.register("enable_forum_topics", enable_forum_topics)?;
    reg.register("create_forum_topic", create_forum_topic)?;
    reg.register("edit_forum_topic", edit_forum_topic)?;
    reg.register("delete_forum_topic", delete_forum_topic)?;
    reg.register("list_chats", list_chats)?;
    reg.register("get_chat", get_chat)?;
    reg.register("search_public_chats", search_public_chats)?;
    reg.register("resolve_username", resolve_username)?;
    reg.register("get_full_chat", get_full_chat)?;
    reg.register("mute_chat", mute_chat)?;
    reg.register("unmute_chat", unmute_chat)?;
    reg.register("archive_chat", archive_chat)?;
    reg.register("unarchive_chat", unarchive_chat)?;
    reg.register("get_common_chats", get_common_chats)?;
    reg.register("get_message_read_by", get_message_read_by)?;
    reg.register("get_message_link", get_message_link)?;
    Ok(())
}

/// Recent messages `get_chat` looks through for the last one of a chat's allowed topics when
/// they cannot be read as one thread (General, or several topics).
const LAST_MESSAGE_TOPIC_WINDOW: i64 = 20;

/// The General topic of a forum.
const GENERAL_TOPIC_ID: i64 = 1;

/// Telegram deletes topic history in batches: a non-zero offset means the request has to be
/// sent again.
const DELETE_TOPIC_MAX_BATCHES: u32 = 100;

const NOT_SUPERGROUP: &str = "Error: The specified chat is not a supergroup.";
const NOT_FORUM_USE_ENABLE: &str = "Error: The specified supergroup does not have forum topics \
     enabled. Use enable_forum_topics first.";

// ---------------------------------------------------------------------------------------------
// Entity facts (marked ids, type names, attribute checks)
// ---------------------------------------------------------------------------------------------

/// The marked id of a chat object: channels `-1000000000000 - id`, basic groups
/// `-id`, anything else (communities, empty chats) the bare id.
pub(crate) fn chat_marked_id(c: &enums::Chat) -> i64 {
    match c {
        enums::Chat::Channel(c) => (-CHANNEL_MARK).saturating_sub(c.id),
        enums::Chat::ChannelForbidden(c) => (-CHANNEL_MARK).saturating_sub(c.id),
        enums::Chat::Chat(c) => c.id.saturating_neg(),
        enums::Chat::Forbidden(c) => c.id.saturating_neg(),
        enums::Chat::Empty(c) => c.id,
        enums::Chat::Community(c) => c.id,
        enums::Chat::CommunityForbidden(c) => c.id,
        _ => 0,
    }
}

/// The marked id of an entity: users keep their id, chats are marked by kind.
pub(crate) fn marked_id(e: &Entity) -> i64 {
    match e {
        Entity::User(u) => u.id,
        Entity::Chat(c) => chat_marked_id(c),
    }
}

/// What the policy checks read from an entity; communities are matched by their bare id.
pub(crate) fn policy_entity(e: &Entity) -> CoreEntity {
    match e {
        Entity::Chat(enums::Chat::Community(c)) => CoreEntity {
            kind: EntityKind::User,
            id: c.id,
            title: Some(c.title.clone()),
            ..CoreEntity::default()
        },
        Entity::Chat(enums::Chat::CommunityForbidden(c)) => CoreEntity {
            kind: EntityKind::User,
            id: c.id,
            title: Some(c.title.clone()),
            ..CoreEntity::default()
        },
        other => core_entity(other),
    }
}

/// The display type of a chat object (`Group (Basic)`, `Supergroup`, `Channel`, ...).
fn chat_type_name(c: &enums::Chat) -> &'static str {
    match c {
        enums::Chat::Chat(_) => "Group (Basic)",
        enums::Chat::Channel(c) => {
            if c.megagroup {
                "Supergroup"
            } else if c.broadcast {
                "Channel"
            } else {
                "Group"
            }
        }
        enums::Chat::Forbidden(_) => "ChatForbidden",
        enums::Chat::Empty(_) => "ChatEmpty",
        enums::Chat::ChannelForbidden(_) => "ChannelForbidden",
        enums::Chat::Community(_) => "Community",
        enums::Chat::CommunityForbidden(_) => "CommunityForbidden",
        _ => "Chat",
    }
}

/// The display type of an entity: `User` or the chat's type.
fn entity_type(e: &Entity) -> &'static str {
    match e {
        Entity::User(_) => "User",
        Entity::Chat(c) => chat_type_name(c),
    }
}

/// The `user` / `group` / `channel` filter kind of an entity, `None` for anything else.
fn filter_type(e: &Entity) -> Option<&'static str> {
    match entity_type(e) {
        "User" => Some("user"),
        "Group (Basic)" | "Group" | "Supergroup" => Some("group"),
        "Channel" => Some("channel"),
        _ => None,
    }
}

/// The TL constructor name of an entity (`User`, `Chat`, `ChannelForbidden`, ...).
fn class_name(e: &Entity) -> &'static str {
    match e {
        Entity::User(_) => "User",
        Entity::Chat(c) => match c {
            enums::Chat::Chat(_) => "Chat",
            enums::Chat::Forbidden(_) => "ChatForbidden",
            enums::Chat::Empty(_) => "ChatEmpty",
            enums::Chat::Channel(_) => "Channel",
            enums::Chat::ChannelForbidden(_) => "ChannelForbidden",
            enums::Chat::Community(_) => "Community",
            enums::Chat::CommunityForbidden(_) => "CommunityForbidden",
            _ => "TLObject",
        },
    }
}

/// The title of a chat object, for the kinds that have one.
pub(crate) fn chat_title(c: &enums::Chat) -> Option<&str> {
    match c {
        enums::Chat::Chat(c) => Some(&c.title),
        enums::Chat::Forbidden(c) => Some(&c.title),
        enums::Chat::Channel(c) => Some(&c.title),
        enums::Chat::ChannelForbidden(c) => Some(&c.title),
        enums::Chat::Community(c) => Some(&c.title),
        enums::Chat::CommunityForbidden(c) => Some(&c.title),
        _ => None,
    }
}

/// The title of an entity; `None` for users.
fn title_of(e: &Entity) -> Option<&str> {
    match e {
        Entity::User(_) => None,
        Entity::Chat(c) => chat_title(c),
    }
}

/// `entity.username` where the object has one (users and channels).
fn username_of(e: &Entity) -> Option<&str> {
    match e {
        Entity::User(u) => u.username.as_deref(),
        Entity::Chat(enums::Chat::Channel(c)) => c.username.as_deref(),
        Entity::Chat(_) => None,
    }
}

/// The channel object of a supergroup or broadcast channel.
fn as_channel(e: &Entity) -> Option<&types::Channel> {
    match e {
        Entity::Chat(enums::Chat::Channel(c)) => Some(c),
        _ => None,
    }
}

/// Whether the entity is a forum supergroup.
fn is_forum(e: &Entity) -> bool {
    as_channel(e).is_some_and(|c| c.forum)
}

/// The input channel of an entity, `None` when it is not a channel.
fn input_channel(e: &Entity) -> Option<enums::InputChannel> {
    e.input_peer().and_then(|p| input_channel_of(&p))
}

/// The display name of a user.
fn user_person_name(u: &types::User) -> String {
    person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted)
}

/// The sanitized name of a dialog: the chat title, else the user's name, else `Unknown`.
fn dialog_title(e: &Entity) -> String {
    if let Some(t) = title_of(e).filter(|t| !t.is_empty()) {
        return sanitize_name(t);
    }
    let name = match e {
        Entity::User(u) => user_person_name(u),
        Entity::Chat(_) => String::new(),
    };
    sanitize_name(if name.is_empty() { "Unknown" } else { &name })
}

/// Converts an integer argument to a 32-bit TL field; `None` when it does not fit.
fn to_i32(v: i64) -> Option<i32> {
    i32::try_from(v).ok()
}

/// A TL date, with zero read as no date.
fn tl_date(date: i32) -> Option<i64> {
    (date != 0).then_some(i64::from(date))
}

/// A Telegram date in ISO 8601 (UTC), or `null` for no date.
fn date_value(date: i32) -> Value {
    tl_date(date).map_or(Value::Null, |d| Value::String(isoformat_utc(d)))
}

/// Whether a client error is the Telegram RPC error of the given name.
fn rpc_is(e: &ResolveError, class: &str) -> bool {
    matches!(e, ResolveError::Rpc(tg_client::Error::Rpc(r)) if r.is(class))
}

/// Whether a client error is a flood wait.
fn is_flood(e: &ResolveError) -> bool {
    matches!(failure_of(e), Failure::FloodWait { .. })
}

/// The generic error reply for a failure that is not a Telegram error (a bad argument type, a
/// value that does not fit its TL field, ...).
pub(crate) fn generic_error(tool: &str) -> String {
    format_error(tool, &Failure::Other, CodePrefix::Auto, None, |_, _| {
        String::new()
    })
    .text
}

/// A non-negative random 63-bit number.
fn random_63() -> i64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(d.as_nanos());
    }
    let v = h.finish() & (u64::MAX >> 1);
    i64::try_from(v).unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// One tool call: argument validation and resolution
// ---------------------------------------------------------------------------------------------

/// Why resolving or calling failed.
pub(crate) enum Fail {
    /// A client error, logged and reported as an error reply.
    Client(ResolveError),
    /// The policy denied access; the optional public message is shown.
    Denied(Option<String>),
    /// The reference needs the user's help; the payload is returned as is.
    Ask(String),
    /// A local failure without a Telegram error.
    Generic,
}

impl From<ResolveError> for Fail {
    fn from(e: ResolveError) -> Self {
        Self::Client(e)
    }
}

impl From<tg_client::Error> for Fail {
    fn from(e: tg_client::Error) -> Self {
        Self::Client(e.into())
    }
}

/// The logged error reply for a [`Fail`].
pub(crate) fn fail_reply(tool: &str, f: &Fail) -> String {
    match f {
        Fail::Client(e) => error_reply(tool, e),
        Fail::Denied(public_message) => {
            format_error(
                tool,
                &Failure::AccessDenied {
                    public_message: public_message.clone(),
                },
                CodePrefix::Auto,
                None,
                |_, _| String::new(),
            )
            .text
        }
        Fail::Ask(payload) => payload.clone(),
        Fail::Generic => generic_error(tool),
    }
}

/// One run of a tool on one account.
pub(crate) struct Call<'a> {
    pub(crate) app: &'a App,
    pub(crate) acc: Arc<Account>,
    pub(crate) tool: &'static str,
    action: PolicyAction,
}

impl Call<'_> {
    /// Validates one chat or user argument and checks it against the policy.
    async fn validate(&self, param: &str, value: &Value) -> Result<Target, String> {
        validate_target(
            self.app,
            Some(&self.acc),
            self.tool,
            param,
            value,
            self.action,
        )
        .await
    }

    /// Resolves a validated argument; `chat_param` tells whether the argument went through the
    /// chat policy checks.
    async fn resolve(&self, target: &Target, chat_param: bool) -> Result<Entity, Fail> {
        let policy = &self.app.policy;
        let checked = chat_param && policy.has_chat_policy();
        let allowlist_applies = checked && policy.allowlist_enabled();
        let res = if allowlist_applies {
            resolve_plain(&self.acc, target).await
        } else {
            resolve_entity(&self.acc, target).await
        };
        let entity = match res {
            Ok(e) => e,
            Err(e) => return Err(self.resolve_failure(target, e)),
        };
        if !checked {
            return Ok(entity);
        }
        let resolved_id = marked_id(&entity);
        let pe = policy_entity(&entity);
        if policy.is_blocked(Some(ChatIdent::Int(resolved_id)), Some(&pe))
            || policy.is_blocked(Some(target.ident()), None)
        {
            return Err(Fail::Denied(None));
        }
        if allowlist_applies {
            if let Target::Id(id) | Target::Alias { id, .. } = target
                && resolved_id != *id
            {
                return Err(Fail::Denied(Some(
                    "Resolved Telegram peer does not match the allowed ID.".into(),
                )));
            }
            if !policy.is_allowed(Some(ChatIdent::Int(resolved_id)), Some(&pe), self.action) {
                return Err(Fail::Denied(Some(
                    "Access to the resolved chat is restricted by TELEGRAM_ALLOWED_CHAT_IDS."
                        .into(),
                )));
            }
        }
        Ok(entity)
    }

    /// `alias_failure` for a reference that did not resolve.
    fn resolve_failure(&self, target: &Target, e: ResolveError) -> Fail {
        let peer_error = match &e {
            ResolveError::NotFound(_) => true,
            ResolveError::Rpc(tg_client::Error::Rpc(r)) => is_peer_error(r.code, &r.message),
            ResolveError::Rpc(_) | ResolveError::Denied(_) | ResolveError::AskUser(_) => false,
        };
        if !peer_error {
            return Fail::Client(e);
        }
        let aliases = self.app.load_aliases();
        let alias_ref;
        let (original, identifier) = match target {
            Target::Id(id) => (Reference::Id(*id), Reference::Id(*id)),
            Target::Alias { id, wording } => {
                alias_ref = AliasRef {
                    id: *id,
                    wording: wording.clone(),
                };
                (Reference::Alias(&alias_ref), Reference::Id(*id))
            }
            Target::Handle(h) => (
                Reference::Text(h),
                apply_alias(h, &aliases).map_or(Reference::Text(h), Reference::Id),
            ),
        };
        match alias_failure(original, identifier, &aliases, self.app.fuzzy) {
            Some(ask) => Fail::Ask(ask.payload),
            None => Fail::Client(e),
        }
    }

    /// Whether the policy lets this call reach the chat.
    fn allowed(&self, ident: Option<ChatIdent<'_>>, e: Option<&CoreEntity>) -> bool {
        self.app.policy.is_allowed(ident, e, self.action)
    }

    /// Whether any chat access policy is active.
    fn policy_active(&self) -> bool {
        self.app.policy.has_chat_policy()
    }
}

/// `get_entity` with a dialog warm-up on a cold cache, without the marked-id fallback.
async fn resolve_plain(acc: &Account, target: &Target) -> Result<Entity, ResolveError> {
    let c = &acc.client;
    match c.get_entity(target.peer_ref()).await {
        Err(ResolveError::NotFound(_)) => {
            if let Ok(mut it) = c.iter_dialogs(DialogParams::default()).await {
                while let Ok(Some(_)) = it.next().await {}
            }
            c.get_entity(target.peer_ref()).await
        }
        other => other,
    }
}

/// Runs a tool body with the selected account.
pub(crate) async fn run<'a, F, Fut>(
    app: &'a App,
    args: &Args,
    tool: &'static str,
    readonly: bool,
    body: F,
) -> Result<String, ToolError>
where
    F: Fn(Call<'a>) -> Fut,
    Fut: Future<Output = String>,
{
    let action = if readonly {
        PolicyAction::Read
    } else {
        PolicyAction::Write
    };
    with_account(app, account_arg(args), readonly, |acc| {
        let call = Call {
            app,
            acc,
            tool,
            action,
        };
        let fut = body(call);
        async move { Ok(fut.await) }
    })
    .await
}

/// The raw value of a chat or user argument.
fn raw_arg(args: &Args, name: &str) -> Value {
    args.raw(name).cloned().unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------------------------
// Messages and forum topics
// ---------------------------------------------------------------------------------------------

/// The forum topic a message sits in: its own id for a topic-creation message, else the
/// topic of its reply header.
fn message_topic_id(m: &enums::Message) -> Option<i64> {
    if let enums::Message::Service(s) = m
        && matches!(s.action, enums::MessageAction::TopicCreate(_))
    {
        return Some(i64::from(s.id));
    }
    let header = match m {
        enums::Message::Message(x) => x.reply_to.as_ref(),
        enums::Message::Service(x) => x.reply_to.as_ref(),
        _ => None,
    };
    if let Some(enums::MessageReplyHeader::MessageReplyHeader(h)) = header
        && h.forum_topic
    {
        return match h.reply_to_top_id {
            Some(t) if t != 0 => Some(i64::from(t)),
            _ => h.reply_to_msg_id.map(i64::from),
        };
    }
    Some(GENERAL_TOPIC_ID)
}

/// Whether a message is in one of the allowed topics (always, when no topics are set).
fn in_allowed_topics(m: &enums::Message, topics: Option<&BTreeSet<WideInt>>) -> bool {
    match topics {
        None => true,
        Some(t) => message_topic_id(m).is_some_and(|id| topic_allowed(t, id)),
    }
}

/// `(id, date)` of a message, when it has a date.
fn id_date(m: &enums::Message) -> Option<(i32, i32)> {
    match m {
        enums::Message::Message(x) if x.date != 0 => Some((x.id, x.date)),
        enums::Message::Service(x) if x.date != 0 => Some((x.id, x.date)),
        _ => None,
    }
}

/// A short message snapshot: id, UTC date with `Z` and `out`.
fn message_snapshot(m: Option<&enums::Message>) -> Option<Value> {
    let m = m?;
    let (id, date) = id_date(m)?;
    let out = match m {
        enums::Message::Message(x) => x.out,
        enums::Message::Service(x) => x.out,
        _ => false,
    };
    let date = isoformat_utc(i64::from(date)).replace("+00:00", "Z");
    Some(json!({"id": id, "date": date, "out": out}))
}

/// The sorted topic ids as TL ints (`None` when one does not fit).
fn topic_list(topics: &BTreeSet<WideInt>) -> Option<Vec<i32>> {
    topics.iter().map(|t| t.as_i64().and_then(to_i32)).collect()
}

/// The newest top message among the allowed topics. Only a flood wait is an
/// error; any other failure gives `None`.
async fn allowed_topic_top(
    acc: &Account,
    entity: &Entity,
    topics: &BTreeSet<WideInt>,
) -> Result<Option<enums::Message>, ResolveError> {
    let (Some(peer), Some(ids)) = (entity.input_peer(), topic_list(topics)) else {
        tracing::warn!("Could not resolve allowed-topic last-message snapshot; omitting metadata.");
        return Ok(None);
    };
    let res = acc
        .client
        .invoke(&functions::messages::GetForumTopicsByID { peer, topics: ids })
        .await;
    let r = match res {
        Ok(enums::messages::ForumTopics::ForumTopics(r)) => r,
        Ok(_) => return Ok(None),
        Err(e) => {
            let e = ResolveError::from(e);
            if is_flood(&e) {
                return Err(e);
            }
            tracing::warn!(
                "Could not resolve allowed-topic last-message snapshot; omitting metadata."
            );
            return Ok(None);
        }
    };
    let mut by_id: HashMap<i32, &enums::Message> = HashMap::new();
    for m in &r.messages {
        let id = match m {
            enums::Message::Message(x) => x.id,
            enums::Message::Service(x) => x.id,
            enums::Message::Empty(x) => x.id,
            _ => continue,
        };
        by_id.insert(id, m);
    }
    let mut best: Option<(&enums::Message, (i32, i32))> = None;
    for topic in &r.topics {
        let enums::ForumTopic::ForumTopic(t) = topic else {
            continue;
        };
        let Some(top) = by_id.get(&t.top_message).copied() else {
            continue;
        };
        let Some((id, date)) = id_date(top) else {
            continue;
        };
        if !message_topic_id(top).is_some_and(|tid| topic_allowed(topics, tid)) {
            continue;
        }
        if best.is_none_or(|(_, key)| (date, id) > key) {
            best = Some((top, (date, id)));
        }
    }
    Ok(best.map(|(m, _)| m.clone()))
}

/// The last-message snapshot of a dialog; for a chat limited to some topics, the newest
/// message of those topics (`None` when the chat is not a forum).
async fn dialog_last_message(
    app: &App,
    acc: &Account,
    dialog: &tg_client::Dialog,
    cache: &mut HashMap<i64, Option<enums::Message>>,
) -> Result<Option<Value>, ResolveError> {
    let entity = &dialog.entity;
    let key = marked_id(entity);
    let pe = policy_entity(entity);
    let allowed = app
        .policy
        .allowed_topics(Some(ChatIdent::Int(key)), Some(&pe));
    let Some(topics) = allowed else {
        return Ok(message_snapshot(dialog.message.as_ref().map(|m| &m.raw)));
    };
    if !is_forum(entity) {
        return Ok(None);
    }
    if let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(key) {
        slot.insert(allowed_topic_top(acc, entity, &topics).await?);
    }
    Ok(message_snapshot(cache.get(&key).and_then(Option::as_ref)))
}

/// The plain text of a rich message, one paragraph per block, read from the reflected blocks.
fn rich_message_text(m: &types::Message) -> String {
    let Some(enums::RichMessage::RichMessage(rm)) = &m.rich_message else {
        return String::new();
    };
    let paragraphs: Vec<String> = rm
        .blocks
        .iter()
        .map(|b| page_lines(&b.reflect()).join("\n"))
        .filter(|p| !p.is_empty())
        .collect();
    paragraphs.join("\n\n")
}

/// A field of a reflected object, `None` when it is missing.
fn field_str<'v>(v: &'v PrettyValue, name: &str) -> Option<&'v PrettyValue> {
    match v {
        PrettyValue::Object { fields, .. } => fields
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, val)| val)
            .filter(|val| !matches!(val, PrettyValue::None)),
        _ => None,
    }
}

/// Whether a reflected object is one of the `RichText` constructors.
fn is_rich_text(v: &PrettyValue) -> bool {
    matches!(v, PrettyValue::Object { name, .. } if name.starts_with("Text") && *name != "TextWithEntities")
}

/// The plain text of a rich text value: strings as is, lists joined, objects through their
/// `texts`, `text`, `alt` or `source` field.
fn rich_text_to_str(v: &PrettyValue) -> String {
    match v {
        PrettyValue::Str(s) => s.clone(),
        PrettyValue::List(items) => items.iter().map(rich_text_to_str).collect(),
        PrettyValue::Object { .. } => ["texts", "text", "alt", "source"]
            .iter()
            .find_map(|f| field_str(v, f))
            .map_or_else(String::new, rich_text_to_str),
        _ => String::new(),
    }
}

/// The text lines of a rich page value, walked through its text-bearing fields.
fn page_lines(v: &PrettyValue) -> Vec<String> {
    const FIELDS: [&str; 10] = [
        "title", "subtitle", "author", "text", "caption", "credit", "items", "blocks", "rows",
        "articles",
    ];
    match v {
        PrettyValue::List(items) => items.iter().flat_map(page_lines).collect(),
        PrettyValue::Object { .. } if is_rich_text(v) => {
            let text = rich_text_to_str(v);
            let text = strconv::strip(&text);
            if text.is_empty() {
                Vec::new()
            } else {
                vec![text.to_owned()]
            }
        }
        PrettyValue::Object { .. } => {
            if let Some(cells) = field_str(v, "cells") {
                let row = page_lines_of_cells(cells).join(" | ");
                return if row.is_empty() {
                    Vec::new()
                } else {
                    vec![row]
                };
            }
            FIELDS
                .iter()
                .filter_map(|f| field_str(v, f))
                .flat_map(page_lines)
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The lines of every cell of a table row.
fn page_lines_of_cells(cells: &PrettyValue) -> Vec<String> {
    match cells {
        PrettyValue::List(items) => items.iter().flat_map(page_lines).collect(),
        _ => Vec::new(),
    }
}

/// The link entities of a message, for `get_link_metadata`.
fn link_entities(m: &types::Message) -> Vec<LinkEntity<'_>> {
    let mut out = Vec::new();
    for e in m.entities.iter().flatten() {
        let (offset, length, kind) = match e {
            enums::MessageEntity::TextUrl(x) => (x.offset, x.length, LinkKind::TextUrl(&x.url)),
            enums::MessageEntity::Url(x) => (x.offset, x.length, LinkKind::Url),
            enums::MessageEntity::MentionName(x) => {
                (x.offset, x.length, LinkKind::MentionName(Some(x.user_id)))
            }
            enums::MessageEntity::InputMessageEntityMentionName(x) => {
                let id = match &x.user_id {
                    enums::InputUser::InputUser(u) => Some(u.user_id),
                    enums::InputUser::FromMessage(u) => Some(u.user_id),
                    _ => None,
                };
                (x.offset, x.length, LinkKind::MentionName(id))
            }
            _ => continue,
        };
        out.push(LinkEntity {
            offset: i64::from(offset),
            length: i64::from(length),
            kind,
        });
    }
    out
}

// ---------------------------------------------------------------------------------------------
// get_chats / list_chats
// ---------------------------------------------------------------------------------------------

/// The index range of `seq[start:end]`: negative indices count from the end and both ends are
/// clamped to the length.
fn char_slice(len: usize, start: i128, end: i128) -> std::ops::Range<usize> {
    let n = i128::try_from(len).unwrap_or(i128::MAX);
    let clamp = |i: i128| -> usize {
        let i = if i < 0 { (i + n).max(0) } else { i.min(n) };
        usize::try_from(i).unwrap_or(0)
    };
    let (s, e) = (clamp(start), clamp(end));
    s..e.max(s)
}

const BOT_DIALOGS: &str = "Error: Listing chats/dialogs is not supported for bot accounts \
     (Telegram API restriction: bots cannot fetch dialog lists).";

async fn get_chats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let page: i64 = args.get("page")?;
    let page_size: i64 = args.get("page_size")?;
    let include_last: bool = args.get("include_last_message")?;
    run(ctx.state(), &args, "get_chats", true, |c| async move {
        match get_chats_body(&c, page, page_size, include_last).await {
            Ok(text) => text,
            Err(e) => fail_reply("get_chats", &e),
        }
    })
    .await
}

async fn get_chats_body(
    c: &Call<'_>,
    page: i64,
    page_size: i64,
    include_last: bool,
) -> Result<String, Fail> {
    let policy_on = c.policy_active();
    let keep = |d: &tg_client::Dialog| {
        !policy_on
            || c.allowed(
                Some(ChatIdent::Int(d.id_marked())),
                Some(&policy_entity(&d.entity)),
            )
    };
    let wanted = i128::from(page) * i128::from(page_size);
    let mut dialogs = Vec::new();
    let mut it = match c.acc.client.iter_dialogs(DialogParams::default()).await {
        Ok(it) => it,
        Err(e) if rpc_is(&e, "BotMethodInvalidError") => return Ok(BOT_DIALOGS.into()),
        Err(e) => return Err(e.into()),
    };
    loop {
        let d = match it.next().await {
            Ok(Some(d)) => d,
            Ok(None) => break,
            Err(e) if rpc_is(&e, "BotMethodInvalidError") => return Ok(BOT_DIALOGS.into()),
            Err(e) => return Err(e.into()),
        };
        if include_last {
            if keep(&d) {
                dialogs.push(d);
                if i128::try_from(dialogs.len()).unwrap_or(i128::MAX) >= wanted {
                    break;
                }
            }
        } else {
            dialogs.push(d);
        }
    }
    if !include_last && policy_on {
        dialogs.retain(|d| keep(d));
    }
    let start = (i128::from(page) - 1) * i128::from(page_size);
    let end = start + i128::from(page_size);
    if start >= i128::try_from(dialogs.len()).unwrap_or(i128::MAX) {
        return Ok("Page out of range.".into());
    }
    let range = char_slice(dialogs.len(), start, end);
    let mut records = Vec::new();
    let mut cache = HashMap::new();
    for d in dialogs.get(range).unwrap_or_default() {
        let mut record = Map::new();
        record.insert("chat_id".into(), json!(marked_id(&d.entity)));
        record.insert("title".into(), json!(dialog_title(&d.entity)));
        if include_last
            && let Some(snapshot) = dialog_last_message(c.app, &c.acc, d, &mut cache).await?
        {
            record.insert("last_message".into(), snapshot);
        }
        records.push(Value::Object(record));
    }
    Ok(format_tool_result(records, None))
}

/// Marked id of a dialog's chat.
trait DialogExt {
    fn id_marked(&self) -> i64;
}

impl DialogExt for tg_client::Dialog {
    fn id_marked(&self) -> i64 {
        marked_id(&self.entity)
    }
}

const NO_CHATS: &str = "No chats found matching the criteria.";

/// Arguments of `list_chats`.
#[allow(clippy::struct_excessive_bools)]
struct ListChats {
    chat_type: Option<String>,
    limit: i64,
    unread_only: bool,
    unmuted_only: bool,
    archived: Option<bool>,
    with_about: bool,
    include_last: bool,
}

async fn list_chats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let p = ListChats {
        chat_type: args.get("chat_type")?,
        limit: args.get("limit")?,
        unread_only: args.get("unread_only")?,
        unmuted_only: args.get("unmuted_only")?,
        archived: args.get("archived")?,
        with_about: args.get("with_about")?,
        include_last: args.get("include_last_message")?,
    };
    let p = &p;
    run(ctx.state(), &args, "list_chats", true, |c| async move {
        if p.limit <= 0 {
            return NO_CHATS.to_owned();
        }
        match list_chats_body(&c, p).await {
            Ok(text) => text,
            Err(e) => fail_reply("list_chats", &e),
        }
    })
    .await
}

/// The chat description for `with_about`.
async fn chat_about(acc: &Account, e: &Entity) -> Result<String, tg_client::Error> {
    let client = &acc.client;
    match e {
        Entity::Chat(enums::Chat::Channel(_)) => {
            let Some(channel) = input_channel(e) else {
                return Ok(String::new());
            };
            let full = client
                .invoke(&functions::channels::GetFullChannel { channel })
                .await?;
            let enums::messages::ChatFull::ChatFull(full) = full else {
                return Ok(String::new());
            };
            Ok(full_about(&full.full_chat))
        }
        Entity::Chat(enums::Chat::Chat(c)) => {
            let full = client
                .invoke(&functions::messages::GetFullChat { chat_id: c.id })
                .await?;
            let enums::messages::ChatFull::ChatFull(full) = full else {
                return Ok(String::new());
            };
            Ok(full_about(&full.full_chat))
        }
        Entity::User(_) => {
            let Some(id) = e.input_peer().and_then(|p| input_user_of(&p)) else {
                return Ok(String::new());
            };
            let full = client.invoke(&functions::users::GetFullUser { id }).await?;
            let enums::users::UserFull::UserFull(full) = full else {
                return Ok(String::new());
            };
            let enums::UserFull::UserFull(u) = &full.full_user else {
                return Ok(String::new());
            };
            Ok(u.about.clone().unwrap_or_default())
        }
        Entity::Chat(_) => Ok(String::new()),
    }
}

/// `full_chat.about`.
fn full_about(f: &enums::ChatFull) -> String {
    match f {
        enums::ChatFull::ChatFull(x) => x.about.clone(),
        enums::ChatFull::ChannelFull(x) => x.about.clone(),
        enums::ChatFull::CommunityFull(x) => x.about.clone(),
        _ => String::new(),
    }
}

/// Unix time now, in fractional seconds.
fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

async fn list_chats_body(c: &Call<'_>, p: &ListChats) -> Result<String, Fail> {
    let mut params = DialogParams::default();
    if let Some(a) = p.archived {
        params = params.archived(a);
    }
    let blocklist = c.app.policy.blocklist_enabled();
    if !blocklist {
        params.limit = Some(p.limit);
    }
    let mut dialogs = Vec::new();
    let mut it = match c.acc.client.iter_dialogs(params).await {
        Ok(it) => it,
        Err(e) if rpc_is(&e, "BotMethodInvalidError") => return Ok(BOT_LIST.into()),
        Err(e) => return Err(e.into()),
    };
    loop {
        let d = match it.next().await {
            Ok(Some(d)) => d,
            Ok(None) => break,
            Err(e) if rpc_is(&e, "BotMethodInvalidError") => return Ok(BOT_LIST.into()),
            Err(e) => return Err(e.into()),
        };
        if blocklist {
            if c.allowed(
                Some(ChatIdent::Int(d.id_marked())),
                Some(&policy_entity(&d.entity)),
            ) {
                dialogs.push(d);
                if i64::try_from(dialogs.len()).unwrap_or(i64::MAX) >= p.limit {
                    break;
                }
            }
        } else {
            dialogs.push(d);
        }
    }
    let wanted_type = p
        .chat_type
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(strconv::lower);
    let now = now_secs();
    let mut records = Vec::new();
    let mut cache = HashMap::new();
    for d in &dialogs {
        let entity = &d.entity;
        if !blocklist
            && c.app.policy.allowlist_enabled()
            && !c.allowed(
                Some(ChatIdent::Int(d.id_marked())),
                Some(&policy_entity(entity)),
            )
        {
            continue;
        }
        if let Some(t) = &wanted_type
            && filter_type(entity) != Some(t.as_str())
        {
            continue;
        }
        if p.archived.is_some_and(|a| d.archived() != a) {
            continue;
        }
        let mut record = Map::new();
        record.insert("chat_id".into(), json!(marked_id(entity)));
        if let Some(title) = title_of(entity) {
            record.insert("title".into(), json!(sanitize_name(title)));
        } else if let Entity::User(u) = entity {
            record.insert("name".into(), json!(sanitize_name(&user_person_name(u))));
        }
        record.insert("type".into(), json!(entity_type(entity)));
        if let Some(u) = username_of(entity).filter(|u| !u.is_empty()) {
            record.insert("username".into(), json!(u));
        }
        let unread = d.raw.unread_count;
        let unread_mark = d.raw.unread_mark;
        let muted = match &d.raw.notify_settings {
            enums::PeerNotifySettings::PeerNotifySettings(ns) => {
                ns.mute_until.is_some_and(|m| f64::from(m) > now)
            }
            _ => false,
        };
        if p.unmuted_only && muted {
            continue;
        }
        if p.unread_only && unread == 0 && !unread_mark {
            continue;
        }
        record.insert("unread".into(), json!(unread));
        if unread_mark {
            record.insert("unread_mark".into(), json!(true));
        }
        record.insert("muted".into(), json!(muted));
        record.insert("archived".into(), json!(d.archived()));
        if d.raw.unread_mentions_count > 0 {
            record.insert("unread_mentions".into(), json!(d.raw.unread_mentions_count));
        }
        if p.with_about {
            let about = if let Ok(a) = chat_about(&c.acc, entity).await {
                a
            } else {
                tracing::warn!("list_chats: failed to fetch one chat description");
                "<error fetching description>".to_owned()
            };
            record.insert(
                "about".into(),
                json!(sanitize_user_content(Some(&about), 200, false)),
            );
        }
        if p.include_last
            && let Some(snapshot) = dialog_last_message(c.app, &c.acc, d, &mut cache).await?
        {
            record.insert("last_message".into(), snapshot);
        }
        records.push(Value::Object(record));
    }
    if records.is_empty() {
        return Ok(NO_CHATS.into());
    }
    Ok(format_tool_result(records, None))
}

const BOT_LIST: &str = "Error: Listing chats is not supported for bot accounts \
     (Telegram API restriction: bots cannot fetch dialog lists).";

// ---------------------------------------------------------------------------------------------
// get_chat / get_full_chat / search / resolve
// ---------------------------------------------------------------------------------------------

async fn get_chat(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let chat_id = &chat_id;
    run(ctx.state(), &args, "get_chat", true, |c| async move {
        let target = match c.validate("chat_id", chat_id).await {
            Ok(t) => t,
            Err(reply) => return reply,
        };
        match get_chat_body(&c, &target).await {
            Ok(text) => text,
            Err(e) => fail_reply("get_chat", &e),
        }
    })
    .await
}

/// The member count of a chat: from the full channel for channels, from the participant list
/// for basic groups (`None` when a participant is missing from the returned users), 1 for users.
async fn participants_total(acc: &Account, e: &Entity) -> Option<Value> {
    let input = e.input_peer()?;
    if let Some(channel) = input_channel_of(&input) {
        let full = acc
            .client
            .invoke(&functions::channels::GetFullChannel { channel })
            .await
            .ok()?;
        let enums::messages::ChatFull::ChatFull(full) = full else {
            return None;
        };
        return match &full.full_chat {
            enums::ChatFull::ChannelFull(f) => {
                Some(f.participants_count.map_or(Value::Null, Value::from))
            }
            _ => None,
        };
    }
    if let enums::InputPeer::Chat(chat) = &input {
        let full = acc
            .client
            .invoke(&functions::messages::GetFullChat {
                chat_id: chat.chat_id,
            })
            .await
            .ok()?;
        let enums::messages::ChatFull::ChatFull(full) = full else {
            return None;
        };
        let enums::ChatFull::ChatFull(f) = &full.full_chat else {
            return None;
        };
        let enums::ChatParticipants::ChatParticipants(p) = &f.participants else {
            return Some(json!(0));
        };
        let known = |id: i64| {
            full.users.iter().any(|u| match u {
                enums::User::User(u) => u.id == id,
                enums::User::Empty(u) => u.id == id,
                _ => false,
            })
        };
        // Count only when every participant is among the returned users.
        let all_known = p.participants.iter().all(|x| {
            known(match x {
                enums::ChatParticipant::ChatParticipant(x) => x.user_id,
                enums::ChatParticipant::Creator(x) => x.user_id,
                enums::ChatParticipant::Admin(x) => x.user_id,
                _ => 0,
            })
        });
        return all_known.then(|| json!(p.participants.len()));
    }
    Some(json!(1))
}

/// `photo.photo_id` when the entity has a photo.
fn photo_id(e: &Entity) -> Option<i64> {
    match e {
        Entity::User(u) => match &u.photo {
            Some(enums::UserProfilePhoto::UserProfilePhoto(p)) => Some(p.photo_id),
            _ => None,
        },
        Entity::Chat(enums::Chat::Chat(c)) => chat_photo_id(&c.photo),
        Entity::Chat(enums::Chat::Channel(c)) => chat_photo_id(&c.photo),
        Entity::Chat(enums::Chat::Community(c)) => chat_photo_id(&c.photo),
        Entity::Chat(_) => None,
    }
}

fn chat_photo_id(p: &enums::ChatPhoto) -> Option<i64> {
    match p {
        enums::ChatPhoto::ChatPhoto(p) => Some(p.photo_id),
        _ => None,
    }
}

/// The name of the last sender: a user's name or a chat's title, else `Unknown`; stripped and
/// sanitized.
fn last_sender_name(sender: Option<&Entity>) -> String {
    let name = match sender {
        None => "Unknown".to_owned(),
        Some(Entity::User(u)) => {
            let n = user_person_name(u);
            if n.is_empty() {
                "Unknown".to_owned()
            } else {
                n
            }
        }
        Some(Entity::Chat(ch)) => chat_title(ch).unwrap_or("Unknown").to_owned(),
    };
    let stripped = strconv::strip(&name);
    sanitize_name(if stripped.is_empty() {
        "Unknown"
    } else {
        stripped
    })
}

async fn get_chat_body(c: &Call<'_>, target: &Target) -> Result<String, Fail> {
    let entity = c.resolve(target, true).await?;
    let pe = policy_entity(&entity);
    if c.policy_active() && !c.allowed(Some(target.ident()), Some(&pe)) {
        let err = c
            .app
            .policy
            .check_access(Some(target.ident()), Some(&pe), PolicyAction::Read);
        return Ok(privacy_refusal("get_chat", err.as_deref()));
    }
    let mut record = Map::new();
    record.insert("id".into(), json!(marked_id(&entity)));
    if let Some(title) = title_of(&entity) {
        record.insert("title".into(), json!(sanitize_name(title)));
        record.insert("type".into(), json!(entity_type(&entity)));
        if let Some(u) = username_of(&entity).filter(|u| !u.is_empty()) {
            record.insert("username".into(), json!(u));
        }
        let total = participants_total(&c.acc, &entity).await;
        record.insert("participants".into(), total.unwrap_or(Value::Null));
    } else if let Entity::User(u) = &entity {
        record.insert("name".into(), json!(sanitize_name(&user_person_name(u))));
        record.insert("type".into(), json!("User"));
        if let Some(n) = u.username.as_deref().filter(|n| !n.is_empty()) {
            record.insert("username".into(), json!(n));
        }
        if let Some(p) = u.phone.as_deref().filter(|p| !p.is_empty()) {
            record.insert("phone".into(), json!(p));
        }
        record.insert("bot".into(), json!(u.bot));
        record.insert("verified".into(), json!(u.verified));
    }
    let photo = photo_id(&entity);
    record.insert("has_photo".into(), json!(photo.is_some()));
    if let Some(id) = photo {
        record.insert("current_avatar_id".into(), json!(id));
    }
    if chat_dialog_meta(c, target, &entity, &mut record)
        .await
        .is_err()
    {
        tracing::warn!("Could not get requested dialog metadata");
    }
    Ok(tg_core::json::dumps_value(&Value::Object(record)))
}

/// Unread count, archive state and the last message of `get_chat`.
async fn chat_dialog_meta(
    c: &Call<'_>,
    target: &Target,
    entity: &Entity,
    record: &mut Map<String, Value>,
) -> Result<(), ()> {
    let input = entity.input_peer().ok_or(())?;
    let dialogs = c
        .acc
        .client
        .invoke(&functions::messages::GetPeerDialogs {
            peers: vec![enums::InputDialogPeer::InputDialogPeer(Box::new(
                types::InputDialogPeer { peer: input },
            ))],
        })
        .await
        .map_err(|_| ())?;
    let enums::messages::PeerDialogs::PeerDialogs(dialogs) = dialogs else {
        return Err(());
    };
    if let Some(d) = dialogs.dialogs.first() {
        let (unread, archived) = match d {
            enums::Dialog::Dialog(d) => (d.unread_count, d.folder_id == Some(1)),
            _ => (0, false),
        };
        record.insert("unread".into(), json!(unread));
        record.insert("archived".into(), json!(archived));
    }
    let pe = policy_entity(entity);
    let allowed = c.app.policy.allowed_topics(Some(target.ident()), Some(&pe));
    let thread = match &allowed {
        Some(t) if is_forum(entity) && t.len() == 1 => t
            .iter()
            .next()
            .and_then(WideInt::as_i64)
            .filter(|&id| id != GENERAL_TOPIC_ID),
        _ => None,
    };
    let reply_to = match thread {
        Some(t) => Some(to_i32(t).ok_or(())?),
        None => None,
    };
    let window = if allowed.is_none() || reply_to.is_some() {
        1
    } else {
        LAST_MESSAGE_TOPIC_WINDOW
    };
    let (kind, id) = entity.peer().ok_or(())?;
    let messages = c
        .acc
        .client
        .iter_messages(
            Some(PeerRef::Peer(kind, id)),
            IterParams {
                limit: Some(window),
                reply_to,
                ..IterParams::default()
            },
        )
        .await
        .map_err(|_| ())?
        .collect()
        .await
        .map_err(|_| ())?;
    let Some(last) = messages
        .iter()
        .find(|m| in_allowed_topics(&m.raw, allowed.as_ref()))
    else {
        return Ok(());
    };
    let mut lm = Map::new();
    lm.insert(
        "sender".into(),
        json!(last_sender_name(last.sender.as_ref())),
    );
    lm.insert("date".into(), date_value(last.date()));
    let (text, links) = match last.as_message() {
        Some(m) => {
            let text = if m.message.is_empty() {
                rich_message_text(m)
            } else {
                m.message.clone()
            };
            let links = link_metadata_dict(Some(&m.message), &link_entities(m));
            (text, links)
        }
        None => (String::new(), Map::new()),
    };
    lm.insert(
        "text".into(),
        json!(sanitize_user_content(
            Some(&text),
            MESSAGE_BODY_MAX_LENGTH,
            false
        )),
    );
    lm.extend(links);
    record.insert("last_message".into(), Value::Object(lm));
    Ok(())
}

async fn get_full_chat(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let chat_id = &chat_id;
    run(ctx.state(), &args, "get_full_chat", true, |c| async move {
        let target = match c.validate("chat_id", chat_id).await {
            Ok(t) => t,
            Err(reply) => return reply,
        };
        match get_full_chat_body(&c, &target).await {
            Ok(text) => text,
            Err(e) => fail_reply("get_full_chat", &e),
        }
    })
    .await
}

async fn get_full_chat_body(c: &Call<'_>, target: &Target) -> Result<String, Fail> {
    let entity = c.resolve(target, true).await?;
    let pe = policy_entity(&entity);
    if c.policy_active() && !c.allowed(Some(target.ident()), Some(&pe)) {
        let err = c
            .app
            .policy
            .check_access(Some(target.ident()), Some(&pe), PolicyAction::Read);
        return Ok(privacy_refusal("get_full_chat", err.as_deref()));
    }
    if matches!(entity, Entity::User(_)) {
        return Err(Fail::Client(ResolveError::NotFound(
            "This chat is a person. get_full_chat describes groups and channels; use get_full_user \
             for a person."
                .to_owned(),
        )));
    }
    let full = if let Entity::Chat(enums::Chat::Chat(ch)) = &entity {
        c.acc
            .client
            .invoke(&functions::messages::GetFullChat { chat_id: ch.id })
            .await?
    } else {
        let channel = input_channel(&entity).ok_or(Fail::Generic)?;
        c.acc
            .client
            .invoke(&functions::channels::GetFullChannel { channel })
            .await?
    };
    let enums::messages::ChatFull::ChatFull(full) = full else {
        return Err(Fail::Generic);
    };
    let chat = full.chats.first();
    let (about, participants_count, linked) = match &full.full_chat {
        enums::ChatFull::ChannelFull(f) => (
            f.about.as_str(),
            f.participants_count.map(i64::from),
            f.linked_chat_id,
        ),
        enums::ChatFull::ChatFull(f) => {
            let count = match &f.participants {
                enums::ChatParticipants::ChatParticipants(p) => {
                    i64::try_from(p.participants.len()).ok()
                }
                _ => None,
            };
            (f.about.as_str(), count, None)
        }
        enums::ChatFull::CommunityFull(f) => (f.about.as_str(), None, None),
        _ => return Err(Fail::Generic),
    };
    let mut result = Map::new();
    result.insert(
        "id".into(),
        chat.map_or(Value::Null, |ch| json!(chat_marked_id(ch))),
    );
    result.insert(
        "title".into(),
        chat.map_or(Value::Null, |ch| {
            json!(sanitize_name_with(
                chat_title(ch),
                tg_core::sanitize::NAME_MAX_LENGTH
            ))
        }),
    );
    let username = match chat {
        Some(enums::Chat::Channel(ch)) => ch.username.clone().map_or(Value::Null, Value::from),
        _ => Value::Null,
    };
    result.insert("username".into(), username);
    result.insert(
        "about".into(),
        json!(sanitize_user_content(Some(about), 1024, false)),
    );
    result.insert(
        "participants_count".into(),
        participants_count.map_or(Value::Null, Value::from),
    );
    result.insert(
        "linked_chat_id".into(),
        linked.map_or(Value::Null, Value::from),
    );
    Ok(jsonfmt::dumps_value(&Value::Object(result)))
}

async fn search_public_chats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let query: String = args.get("query")?;
    let limit: i64 = args.get("limit")?;
    let query = query.as_str();
    run(
        ctx.state(),
        &args,
        "search_public_chats",
        true,
        |c| async move {
            let res = async {
                let limit = to_i32(limit).ok_or(Fail::Generic)?;
                let found = c
                    .acc
                    .client
                    .invoke(&functions::contacts::Search {
                        broadcasts: false,
                        bots: false,
                        q: query.to_owned(),
                        limit,
                    })
                    .await?;
                let enums::contacts::Found::Found(found) = found else {
                    return Err(Fail::Generic);
                };
                // (policy view, `format_entity` record) per chat, then per user.
                let mut all: Vec<(CoreEntity, Map<String, Value>)> = Vec::new();
                for ch in &found.chats {
                    let pe = policy_entity(&Entity::Chat(ch.clone()));
                    let record = match ch {
                        enums::Chat::Community(_) | enums::Chat::CommunityForbidden(_) => {
                            let mut m = Map::new();
                            m.insert("id".into(), json!(chat_marked_id(ch)));
                            m.insert(
                                "name".into(),
                                json!(sanitize_name(chat_title(ch).unwrap_or(""))),
                            );
                            m.insert("type".into(), json!("channel"));
                            m
                        }
                        _ => format_entity(&pe),
                    };
                    all.push((pe, record));
                }
                for u in &found.users {
                    let pe = match u {
                        enums::User::User(u) => core_entity(&Entity::User(u.clone())),
                        enums::User::Empty(u) => CoreEntity {
                            kind: EntityKind::UserEmpty,
                            id: u.id,
                            ..CoreEntity::default()
                        },
                        _ => continue,
                    };
                    let record = format_entity(&pe);
                    all.push((pe, record));
                }
                if c.policy_active() {
                    all.retain(|(e, _)| c.allowed(Some(ChatIdent::Int(e.marked_id())), Some(e)));
                }
                let list: Vec<Value> = all.into_iter().map(|(_, r)| Value::Object(r)).collect();
                Ok::<_, Fail>(jsonfmt::dumps_indent2(&list).unwrap_or_default())
            }
            .await;
            res.unwrap_or_else(|e| fail_reply("search_public_chats", &e))
        },
    )
    .await
}

/// Telegram link routes of the same shape as a username link that are not usernames.
const RESERVED_LINK_PATHS: [&str; 20] = [
    "addemoji",
    "addlist",
    "addstickers",
    "addstyle",
    "addtheme",
    "auction",
    "boost",
    "call",
    "confirmphone",
    "contact",
    "giftcode",
    "invoice",
    "joinchat",
    "login",
    "newbot",
    "oauth",
    "proxy",
    "setlanguage",
    "share",
    "socks",
];

/// Strips an ASCII prefix, ignoring case.
fn strip_prefix_ci<'s>(s: &'s str, prefix: &str) -> Option<&'s str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| s.get(prefix.len()..))
        .flatten()
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// A `[A-Za-z0-9_]{4,32}` run at the start of `s` and the rest.
fn name_run(s: &str) -> Option<(&str, &str)> {
    let end = s.find(|c: char| !is_name_char(c)).unwrap_or(s.len());
    let (name, rest) = s.split_at(end);
    (4..=32).contains(&name.len()).then_some((name, rest))
}

/// `(?:/[0-9]+)?/?(?:[?#].*)?` up to the end.
fn link_tail_ok(t: &str) -> bool {
    let end_ok = |u: &str| u.is_empty() || u.starts_with('?') || u.starts_with('#');
    let Some(after) = t.strip_prefix('/') else {
        return end_ok(t);
    };
    let digits = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    if digits > 0 {
        let u = after.get(digits..).unwrap_or("");
        let u = u.strip_prefix('/').unwrap_or(u);
        return end_ok(u);
    }
    end_ok(after)
}

/// Matches a whole `t.me` / `telegram.me` link: `(preview, name)`, the `s/<name>` preview form
/// or the plain name.
fn match_username_link(clean: &str) -> Option<(Option<&str>, Option<&str>)> {
    let mut rest = clean;
    if let Some(r) = strip_prefix_ci(rest, "https://") {
        rest = r;
    } else if let Some(r) = strip_prefix_ci(rest, "http://") {
        rest = r;
    }
    if let Some(r) = strip_prefix_ci(rest, "www.") {
        rest = r;
    }
    rest = strip_prefix_ci(rest, "t.me/").or_else(|| strip_prefix_ci(rest, "telegram.me/"))?;
    if let Some(after) = rest.strip_prefix("s/")
        && let Some((preview, tail)) = name_run(after)
        && link_tail_ok(tail)
    {
        return Some((Some(preview), None));
    }
    let (name, tail) = name_run(rest)?;
    link_tail_ok(tail).then_some((None, Some(name)))
}

/// A username from `@name`, a `t.me` link or a bare name, without the prefix, query and
/// trailing slash.
#[must_use]
pub fn normalize_username(username: &str) -> String {
    if username.is_empty() {
        return String::new();
    }
    let mut clean = strconv::strip(username);
    if let Some((preview, name)) = match_username_link(clean) {
        if let Some(p) = preview {
            return p.to_owned();
        }
        if let Some(n) = name
            && !RESERVED_LINK_PATHS.contains(&strconv::lower(n).as_str())
        {
            return n.to_owned();
        }
    }
    for prefix in ["https://t.me/", "http://t.me/", "t.me/"] {
        if let Some(r) = clean.strip_prefix(prefix) {
            clean = r;
            break;
        }
    }
    let clean = clean.trim_start_matches('@').trim_end_matches('/');
    let clean = clean.split('?').next().unwrap_or("");
    strconv::strip(clean).to_owned()
}

async fn resolve_username(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let username: String = args.get("username")?;
    let username = username.as_str();
    run(
        ctx.state(),
        &args,
        "resolve_username",
        true,
        |c| async move {
            match resolve_username_body(&c, username).await {
                Ok(text) => text,
                Err(e) => fail_reply("resolve_username", &e),
            }
        },
    )
    .await
}

async fn resolve_username_body(c: &Call<'_>, username: &str) -> Result<String, Fail> {
    let clean = normalize_username(username);
    if clean.is_empty() {
        return Ok("Error: Invalid username: must be a non-empty alphanumeric username.".into());
    }
    let policy = &c.app.policy;
    if policy.is_blocked(Some(ChatIdent::Str(&clean)), None) {
        return Ok(policy
            .check_access(Some(ChatIdent::Str(&clean)), None, PolicyAction::Read)
            .unwrap_or_default());
    }
    let r = c
        .acc
        .client
        .invoke(&functions::contacts::ResolveUsername {
            username: clean.clone(),
            referer: None,
        })
        .await?;
    let enums::contacts::ResolvedPeer::ResolvedPeer(r) = r else {
        return Err(Fail::Generic);
    };
    let (peer_id, peer_type) = match &r.peer {
        enums::Peer::User(p) => (Some(p.user_id), "user"),
        enums::Peer::Channel(p) => (
            Some((-CHANNEL_MARK).saturating_sub(p.channel_id)),
            "channel",
        ),
        enums::Peer::Chat(p) => (Some(p.chat_id.saturating_neg()), "chat"),
        _ => (None, "unknown"),
    };
    let mut info = Map::new();
    info.insert("query".into(), json!(username));
    info.insert("username".into(), json!(clean));
    info.insert("peer_id".into(), peer_id.map_or(Value::Null, Value::from));
    info.insert("peer_type".into(), json!(peer_type));
    let entity: Option<Entity> = match r.users.first() {
        Some(enums::User::User(u)) => Some(Entity::User(u.clone())),
        Some(_) => None,
        None => r.chats.first().cloned().map(Entity::Chat),
    };
    let pe = match (r.users.first(), &entity) {
        (Some(enums::User::Empty(u)), _) => Some(CoreEntity {
            kind: EntityKind::UserEmpty,
            id: u.id,
            ..CoreEntity::default()
        }),
        (_, Some(e)) => Some(policy_entity(e)),
        _ => None,
    };
    let ident = peer_id.map(ChatIdent::Int);
    if c.policy_active() && !c.allowed(ident, pe.as_ref()) {
        return Ok(policy
            .check_access(ident, pe.as_ref(), PolicyAction::Read)
            .unwrap_or_default());
    }
    if let Some(u) = r.users.first() {
        let empty = String::new();
        let (id, first, last, phone, bot, verified) = match u {
            enums::User::User(u) => (
                u.id,
                u.first_name.as_ref().unwrap_or(&empty),
                u.last_name.as_ref().unwrap_or(&empty),
                u.phone.clone(),
                u.bot,
                u.verified,
            ),
            enums::User::Empty(u) => (u.id, &empty, &empty, None, false, false),
            _ => (peer_id.unwrap_or(0), &empty, &empty, None, false, false),
        };
        info.insert("id".into(), json!(id));
        info.insert(
            "first_name".into(),
            json!(sanitize_user_content(
                Some(first),
                DEFAULT_MAX_LENGTH,
                false
            )),
        );
        info.insert(
            "last_name".into(),
            json!(sanitize_user_content(Some(last), DEFAULT_MAX_LENGTH, false)),
        );
        info.insert("phone".into(), phone.map_or(Value::Null, Value::from));
        info.insert("is_bot".into(), json!(bot));
        info.insert("verified".into(), json!(verified));
    } else if let Some(ch) = r.chats.first() {
        let participants = match ch {
            enums::Chat::Chat(x) => Value::from(x.participants_count),
            enums::Chat::Channel(x) => x.participants_count.map_or(Value::Null, Value::from),
            _ => Value::Null,
        };
        let (broadcast, megagroup) = match ch {
            enums::Chat::Channel(x) => (x.broadcast, x.megagroup),
            _ => (false, false),
        };
        info.insert("id".into(), json!(chat_marked_id(ch)));
        info.insert(
            "title".into(),
            json!(sanitize_user_content(
                Some(chat_title(ch).unwrap_or("")),
                DEFAULT_MAX_LENGTH,
                false
            )),
        );
        info.insert("participants_count".into(), participants);
        info.insert("broadcast".into(), json!(broadcast));
        info.insert("megagroup".into(), json!(megagroup));
    }
    Ok(jsonfmt::dumps_indent2(&Value::Object(info)).unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// Joining, notifications, folders
// ---------------------------------------------------------------------------------------------

async fn subscribe_public_channel(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let channel = raw_arg(&args, "channel");
    let channel = &channel;
    run(
        ctx.state(),
        &args,
        "subscribe_public_channel",
        false,
        |c| async move {
            let target = match c.validate("channel", channel).await {
                Ok(t) => t,
                Err(reply) => return reply,
            };
            let entity = match c.resolve(&target, true).await {
                Ok(e) => e,
                Err(Fail::Client(e)) if rpc_is(&e, "ChannelPrivateError") => {
                    return PRIVATE_CHANNEL.into();
                }
                Err(e) => return fail_reply(c.tool, &e),
            };
            let Some(input) = input_channel(&entity) else {
                return generic_error(c.tool);
            };
            let res = c
                .acc
                .client
                .invoke(&functions::channels::JoinChannel {
                    for_news: false,
                    channel: input,
                })
                .await;
            let title = |fallback: &str| {
                let t = match &entity {
                    Entity::User(u) => u.username.clone(),
                    Entity::Chat(ch) => chat_title(ch).map(str::to_owned),
                };
                sanitize_name_with(
                    Some(t.as_deref().unwrap_or(fallback)),
                    tg_core::sanitize::NAME_MAX_LENGTH,
                )
            };
            match res {
                Ok(_) => format!("Subscribed to {}.", title("Unknown channel")),
                Err(e) => {
                    let e = ResolveError::from(e);
                    if rpc_is(&e, "UserAlreadyParticipantError") {
                        format!("Already subscribed to {}.", title("this channel"))
                    } else if rpc_is(&e, "ChannelPrivateError") {
                        PRIVATE_CHANNEL.into()
                    } else {
                        error_reply(c.tool, &e)
                    }
                }
            }
        },
    )
    .await
}

const PRIVATE_CHANNEL: &str =
    "Error: Cannot subscribe: this channel is private or requires an invite link.";

/// Shared body of `mute_chat` / `unmute_chat`.
async fn set_chat_muted(
    ctx: ToolContext<App>,
    args: Args,
    muted: bool,
) -> Result<String, ToolError> {
    let tool = if muted { "mute_chat" } else { "unmute_chat" };
    let chat_id = raw_arg(&args, "chat_id");
    let chat_id = &chat_id;
    let mute = if muted {
        match MuteSettings::from_args(&args, super::when::now_unix()) {
            Ok(m) => m,
            Err(m) => return Ok(tg_core::errors::validation_refusal(tool, &m)),
        }
    } else {
        MuteSettings::unmuted()
    };
    let mute = &mute;
    run(ctx.state(), &args, tool, false, |c| async move {
        let target = match c.validate("chat_id", chat_id).await {
            Ok(t) => t,
            Err(reply) => return reply,
        };
        let res = async {
            let entity = c.resolve(&target, true).await?;
            let peer = entity.input_peer().ok_or(Fail::Generic)?;
            c.acc
                .client
                .invoke(&functions::account::UpdateNotifySettings {
                    peer: enums::InputNotifyPeer::InputNotifyPeer(Box::new(
                        types::InputNotifyPeer { peer },
                    )),
                    settings: mute.input_settings(),
                })
                .await?;
            Ok::<_, Fail>(())
        }
        .await;
        match res {
            Ok(()) => mute.done_message(&target),
            Err(e) => fail_reply(tool, &e),
        }
    })
    .await
}

/// The notification change `mute_chat` / `unmute_chat` makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MuteSettings {
    /// Unix time notifications come back; `i32::MAX` is forever, `0` unmutes.
    mute_until: i32,
    /// Whether message previews show in notifications; `None` leaves it as it is.
    show_previews: Option<bool>,
}

impl MuteSettings {
    fn unmuted() -> Self {
        Self {
            mute_until: 0,
            show_previews: None,
        }
    }

    /// Reads `mute_for` (forever when null) and `show_previews`.
    fn from_args(args: &Args, now: i64) -> Result<Self, String> {
        use super::when::{Span, span_arg};
        let mute_until = match span_arg(&raw_arg(args, "mute_for"), "mute_for")? {
            None | Some(Span::Forever) => i32::MAX,
            Some(Span::Seconds(s)) if s <= 0 => {
                return Err(
                    "Error: mute_for must be positive; use unmute_chat to unmute.".to_owned(),
                );
            }
            Some(Span::Seconds(s)) => i32::try_from(now.saturating_add(s)).unwrap_or(i32::MAX),
        };
        let show_previews = args.raw("show_previews").and_then(Value::as_bool);
        Ok(Self {
            mute_until,
            show_previews,
        })
    }

    fn input_settings(self) -> enums::InputPeerNotifySettings {
        enums::InputPeerNotifySettings::InputPeerNotifySettings(Box::new(
            types::InputPeerNotifySettings {
                show_previews: self.show_previews,
                silent: None,
                mute_until: Some(self.mute_until),
                sound: None,
                stories_muted: None,
                stories_hide_sender: None,
                stories_sound: None,
            },
        ))
    }

    fn done_message(self, target: &Target) -> String {
        let mut text = match self.mute_until {
            0 => format!("Chat {target} unmuted."),
            i32::MAX => format!("Chat {target} muted."),
            t => format!("Chat {target} muted until {}.", isoformat_utc(i64::from(t))),
        };
        match self.show_previews {
            Some(true) => text.push_str(" Message previews are shown."),
            Some(false) => text.push_str(" Message previews are hidden."),
            None => {}
        }
        text
    }
}

#[cfg(test)]
mod mute_tests {
    use super::*;

    fn args(v: Value) -> Args {
        match v {
            Value::Object(map) => Args::from_validated(map),
            _ => Args::default(),
        }
    }

    #[test]
    fn mute_settings() {
        let now = 1_700_000_000;
        let read = |v: Value| MuteSettings::from_args(&args(v), now);
        let forever = read(json!({"mute_for": null, "show_previews": null})).unwrap();
        assert_eq!(forever.mute_until, i32::MAX);
        assert_eq!(forever.show_previews, None);
        assert_eq!(forever.done_message(&Target::Id(5)), "Chat 5 muted.");
        assert_eq!(read(json!({"mute_for": "forever"})).unwrap(), forever);
        let hours = read(json!({"mute_for": "8h", "show_previews": false})).unwrap();
        assert_eq!(hours.mute_until, 1_700_028_800);
        assert_eq!(
            hours.done_message(&Target::Id(5)),
            "Chat 5 muted until 2023-11-15T06:13:20+00:00. Message previews are hidden."
        );
        let enums::InputPeerNotifySettings::InputPeerNotifySettings(sent) = hours.input_settings()
        else {
            panic!("unexpected settings");
        };
        assert_eq!(sent.mute_until, Some(1_700_028_800));
        assert_eq!(sent.show_previews, Some(false));
        assert_eq!(
            read(json!({"mute_for": 60})).unwrap().mute_until,
            1_700_000_060
        );
        assert!(read(json!({"mute_for": 0})).is_err());
        assert!(read(json!({"mute_for": "later"})).is_err());
        assert_eq!(
            MuteSettings::unmuted().done_message(&Target::Id(5)),
            "Chat 5 unmuted."
        );
    }
}

async fn mute_chat(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    set_chat_muted(ctx, args, true).await
}

async fn unmute_chat(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    set_chat_muted(ctx, args, false).await
}

/// Shared body of `archive_chat` / `unarchive_chat`.
async fn move_to_folder(
    ctx: ToolContext<App>,
    args: Args,
    archive: bool,
) -> Result<String, ToolError> {
    let tool = if archive {
        "archive_chat"
    } else {
        "unarchive_chat"
    };
    let chat_id = raw_arg(&args, "chat_id");
    let chat_id = &chat_id;
    run(ctx.state(), &args, tool, false, |c| async move {
        let target = match c.validate("chat_id", chat_id).await {
            Ok(t) => t,
            Err(reply) => return reply,
        };
        let res = async {
            let entity = c.resolve(&target, true).await?;
            let peer = entity.input_peer().ok_or(Fail::Generic)?;
            c.acc
                .client
                .invoke(&functions::folders::EditPeerFolders {
                    folder_peers: vec![enums::InputFolderPeer::InputFolderPeer(Box::new(
                        types::InputFolderPeer {
                            peer,
                            folder_id: i32::from(archive),
                        },
                    ))],
                })
                .await?;
            Ok::<_, Fail>(())
        }
        .await;
        match res {
            Ok(()) => format!(
                "Chat {target} {}.",
                if archive { "archived" } else { "unarchived" }
            ),
            Err(e) => fail_reply(tool, &e),
        }
    })
    .await
}

async fn archive_chat(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    move_to_folder(ctx, args, true).await
}

async fn unarchive_chat(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    move_to_folder(ctx, args, false).await
}

// ---------------------------------------------------------------------------------------------
// Forum topics
// ---------------------------------------------------------------------------------------------

/// The refusal for a chat that is not a forum supergroup, `None` when it is one.
fn forum_supergroup_error(e: &Entity) -> Option<&'static str> {
    match as_channel(e) {
        Some(ch) if ch.megagroup => (!ch.forum).then_some(NOT_FORUM_USE_ENABLE),
        _ => Some(NOT_SUPERGROUP),
    }
}

/// Validates `chat_id` and resolves it; `Err` is the reply.
async fn chat_entity(c: &Call<'_>, chat_id: &Value) -> Result<(Target, Entity), String> {
    let target = c.validate("chat_id", chat_id).await?;
    match c.resolve(&target, true).await {
        Ok(e) => Ok((target, e)),
        Err(e) => Err(fail_reply(c.tool, &e)),
    }
}

async fn list_topics(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let limit: i64 = args.get("limit")?;
    let offset_topic: i64 = args.get("offset_topic")?;
    let search: Option<String> = args.get("search_query")?;
    let (chat_id, search) = (&chat_id, search.as_deref());
    run(ctx.state(), &args, "list_topics", true, |c| async move {
        let (target, entity) = match chat_entity(&c, chat_id).await {
            Ok(x) => x,
            Err(reply) => return reply,
        };
        match list_topics_body(&c, &target, &entity, limit, offset_topic, search).await {
            Ok(text) => text,
            Err(e) => fail_reply(c.tool, &e),
        }
    })
    .await
}

async fn list_topics_body(
    c: &Call<'_>,
    target: &Target,
    entity: &Entity,
    limit: i64,
    offset_topic: i64,
    search: Option<&str>,
) -> Result<String, Fail> {
    let Some(ch) = as_channel(entity).filter(|ch| ch.megagroup) else {
        return Ok(NOT_SUPERGROUP.into());
    };
    if !ch.forum {
        return Ok("The specified supergroup does not have forum topics enabled.".into());
    }
    let pe = policy_entity(entity);
    let allowed = c.app.policy.allowed_topics(Some(target.ident()), Some(&pe));
    let peer = entity.input_peer().ok_or(Fail::Generic)?;
    let result = match &allowed {
        None => {
            c.acc
                .client
                .invoke(&functions::messages::GetForumTopics {
                    peer,
                    q: search.filter(|q| !q.is_empty()).map(str::to_owned),
                    icon_emoji_id: None,
                    closed: None,
                    offset_date: 0,
                    offset_id: 0,
                    offset_topic: to_i32(offset_topic).ok_or(Fail::Generic)?,
                    limit: to_i32(limit).ok_or(Fail::Generic)?,
                })
                .await?
        }
        Some(topics) => {
            c.acc
                .client
                .invoke(&functions::messages::GetForumTopicsByID {
                    peer,
                    topics: topic_list(topics).ok_or(Fail::Generic)?,
                })
                .await?
        }
    };
    let enums::messages::ForumTopics::ForumTopics(result) = result else {
        return Ok("No topics found for this chat.".into());
    };
    let topic_title = |t: &enums::ForumTopic| -> Option<String> {
        match t {
            enums::ForumTopic::ForumTopic(t) => Some(t.title.clone()),
            _ => None,
        }
    };
    let topic_id = |t: &enums::ForumTopic| match t {
        enums::ForumTopic::ForumTopic(t) => t.id,
        enums::ForumTopic::Deleted(t) => t.id,
        _ => 0,
    };
    let mut topics: Vec<&enums::ForumTopic> = result.topics.iter().collect();
    if let Some(allowed) = &allowed {
        let query = strconv::casefold(search.unwrap_or(""));
        topics.retain(|t| {
            topic_allowed(allowed, i64::from(topic_id(t)))
                && strconv::casefold(&topic_title(t).unwrap_or_default()).contains(&query)
        });
    }
    if topics.is_empty() {
        return Ok("No topics found for this chat.".into());
    }
    let mut by_id: HashMap<i32, &enums::Message> = HashMap::new();
    for m in &result.messages {
        let id = match m {
            enums::Message::Message(x) => x.id,
            enums::Message::Service(x) => x.id,
            enums::Message::Empty(x) => x.id,
            _ => continue,
        };
        by_id.insert(id, m);
    }
    let mut records = Vec::new();
    for t in topics {
        let mut record = Map::new();
        record.insert("id".into(), json!(topic_id(t)));
        let title = topic_title(t).filter(|s| !s.is_empty());
        record.insert(
            "title".into(),
            json!(sanitize_user_content(
                Some(title.as_deref().unwrap_or("(no title)")),
                256,
                false
            )),
        );
        if let enums::ForumTopic::ForumTopic(t) = t {
            if t.unread_count != 0 {
                record.insert("unread".into(), json!(t.unread_count));
            }
            record.insert("closed".into(), json!(t.closed));
            record.insert("hidden".into(), json!(t.hidden));
            if let Some((_, date)) = by_id.get(&t.top_message).and_then(|m| id_date(m)) {
                record.insert(
                    "last_activity".into(),
                    json!(isoformat_utc(i64::from(date))),
                );
            }
        } else {
            record.insert("closed".into(), json!(false));
            record.insert("hidden".into(), json!(false));
        }
        records.push(Value::Object(record));
    }
    Ok(format_tool_result(records, None))
}

async fn mark_topic_as_read(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let topic_id: i64 = args.get("topic_id")?;
    let chat_id = &chat_id;
    run(
        ctx.state(),
        &args,
        "mark_topic_as_read",
        false,
        |c| async move {
            let (target, entity) = match chat_entity(&c, chat_id).await {
                Ok(x) => x,
                Err(reply) => return reply,
            };
            match mark_topic_body(&c, &target, &entity, topic_id).await {
                Ok(text) => text,
                Err(e) => fail_reply(c.tool, &e),
            }
        },
    )
    .await
}

async fn mark_topic_body(
    c: &Call<'_>,
    target: &Target,
    entity: &Entity,
    topic_id: i64,
) -> Result<String, Fail> {
    let marked = marked_id(entity);
    if let Some(err) = c.app.policy.read_status_error(marked) {
        return Ok(privacy_refusal(c.tool, Some(err)));
    }
    if !as_channel(entity).is_some_and(|ch| ch.megagroup) {
        return Ok(NOT_SUPERGROUP.into());
    }
    let peer = entity.input_peer().ok_or(Fail::Generic)?;
    let tid = to_i32(topic_id).ok_or(Fail::Generic)?;
    let result = c
        .acc
        .client
        .invoke(&functions::messages::GetForumTopicsByID {
            peer: peer.clone(),
            topics: vec![tid],
        })
        .await?;
    let enums::messages::ForumTopics::ForumTopics(result) = result else {
        return Ok(format!("Topic {topic_id} not found in chat {target}."));
    };
    let topic = result.topics.iter().find(|t| match t {
        enums::ForumTopic::ForumTopic(t) => t.id == tid,
        enums::ForumTopic::Deleted(t) => t.id == tid,
        _ => false,
    });
    let Some(enums::ForumTopic::ForumTopic(topic)) = topic else {
        return Ok(format!("Topic {topic_id} not found in chat {target}."));
    };
    if topic.top_message == 0 {
        return Ok(format!("Topic {topic_id} has no top message."));
    }
    if let Some(err) = c.app.policy.read_status_error(marked) {
        return Ok(privacy_refusal(c.tool, Some(err)));
    }
    c.acc
        .client
        .invoke(&functions::messages::ReadDiscussion {
            peer,
            msg_id: tid,
            read_max_id: topic.top_message,
        })
        .await?;
    Ok(format!(
        "Marked all messages as read in topic {topic_id} of chat {target}."
    ))
}

async fn list_forum_topic_icons(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    run(
        ctx.state(),
        &args,
        "list_forum_topic_icons",
        true,
        |c| async move {
            let res = c
                .acc
                .client
                .invoke(&functions::messages::GetStickerSet {
                    stickerset: enums::InputStickerSet::EmojiDefaultTopicIcons,
                    hash: 0,
                })
                .await;
            let set = match res {
                Ok(set) => set,
                Err(e) => return error_reply(c.tool, &e.into()),
            };
            let enums::messages::StickerSet::StickerSet(set) = set else {
                return format_tool_result(Vec::new(), None);
            };
            let mut doc_to_emoticon: HashMap<i64, &str> = HashMap::new();
            for pack in &set.packs {
                let enums::StickerPack::StickerPack(pack) = pack else {
                    continue;
                };
                for id in &pack.documents {
                    doc_to_emoticon.entry(*id).or_insert(&pack.emoticon);
                }
            }
            let mut records = Vec::new();
            for doc in &set.documents {
                let (id, attrs): (i64, &[enums::DocumentAttribute]) = match doc {
                    enums::Document::Document(d) => (d.id, &d.attributes),
                    enums::Document::Empty(d) => (d.id, &[]),
                    _ => continue,
                };
                let mut alt: &str = doc_to_emoticon.get(&id).copied().unwrap_or("");
                for a in attrs {
                    if let enums::DocumentAttribute::CustomEmoji(ce) = a
                        && !ce.alt.is_empty()
                    {
                        alt = &ce.alt;
                    }
                }
                records.push(json!({
                    "icon_emoji_id": id.to_string(),
                    "emoji": sanitize_user_content(Some(alt), DEFAULT_MAX_LENGTH, false),
                }));
            }
            format_tool_result(records, None)
        },
    )
    .await
}

async fn enable_forum_topics(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let tabs: bool = args.get("tabs")?;
    let chat_id = &chat_id;
    run(
        ctx.state(),
        &args,
        "enable_forum_topics",
        false,
        |c| async move {
            let (_, entity) = match chat_entity(&c, chat_id).await {
                Ok(x) => x,
                Err(reply) => return reply,
            };
            let Some(ch) = as_channel(&entity).filter(|ch| ch.megagroup) else {
                return NOT_SUPERGROUP.into();
            };
            let title = sanitize_name(&ch.title);
            if ch.forum {
                return format!("Forum topics already enabled for {title}.");
            }
            let Some(channel) = input_channel(&entity) else {
                return generic_error(c.tool);
            };
            let res = c
                .acc
                .client
                .invoke(&functions::channels::ToggleForum {
                    channel,
                    enabled: true,
                    tabs,
                    sidebar: false,
                })
                .await;
            match res {
                Ok(_) => format!("Forum topics enabled for {title}."),
                Err(e) => error_reply(c.tool, &e.into()),
            }
        },
    )
    .await
}

/// The id of a newly created topic: the first message id (or update id) found in the updates.
fn created_topic_id(result: &enums::Updates) -> Option<i64> {
    let v = result.reflect();
    let int_of = |v: Option<&PrettyValue>| match v {
        Some(PrettyValue::Int(i)) => Some(*i),
        _ => None,
    };
    if let Some(PrettyValue::List(updates)) = field_str(&v, "updates") {
        for u in updates {
            if let Some(id) = int_of(field_str(u, "message").and_then(|m| field_str(m, "id"))) {
                return Some(id);
            }
            if let Some(id) = int_of(field_str(u, "id")) {
                return Some(id);
            }
        }
    }
    int_of(field_str(&v, "message").and_then(|m| field_str(m, "id")))
}

async fn create_forum_topic(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let title: String = args.get("title")?;
    let icon_color: Option<i64> = args.get("icon_color")?;
    let icon_emoji_id: Option<i64> = args.get("icon_emoji_id")?;
    let (chat_id, title) = (&chat_id, title.as_str());
    run(
        ctx.state(),
        &args,
        "create_forum_topic",
        false,
        |c| async move {
            let (_, entity) = match chat_entity(&c, chat_id).await {
                Ok(x) => x,
                Err(reply) => return reply,
            };
            if let Some(err) = forum_supergroup_error(&entity) {
                return err.into();
            }
            let clean_title = sanitize_user_content(Some(title), 128, false);
            let res = async {
                let peer = entity.input_peer().ok_or(Fail::Generic)?;
                let icon_color = match icon_color {
                    Some(v) => Some(to_i32(v).ok_or(Fail::Generic)?),
                    None => None,
                };
                let updates = c
                    .acc
                    .client
                    .invoke(&functions::messages::CreateForumTopic {
                        title_missing: false,
                        peer,
                        title: clean_title.clone(),
                        icon_color,
                        icon_emoji_id,
                        random_id: random_63(),
                        send_as: None,
                    })
                    .await?;
                Ok::<_, Fail>(created_topic_id(&updates))
            }
            .await;
            match res {
                Ok(topic_id) => {
                    let mut record = Map::new();
                    record.insert("chat_id".into(), json!(marked_id(&entity)));
                    record.insert("title".into(), json!(clean_title));
                    if let Some(id) = topic_id {
                        record.insert("topic_id".into(), json!(id));
                    }
                    format_tool_result(vec![Value::Object(record)], None)
                }
                Err(e) => fail_reply(c.tool, &e),
            }
        },
    )
    .await
}

/// Arguments of `edit_forum_topic`.
struct EditTopic {
    topic_id: i64,
    title: Option<String>,
    icon_emoji_id: Option<i64>,
    closed: Option<bool>,
    hidden: Option<bool>,
}

async fn edit_forum_topic(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let p = EditTopic {
        topic_id: args.get("topic_id")?,
        title: args.get("title")?,
        icon_emoji_id: args.get("icon_emoji_id")?,
        closed: args.get("closed")?,
        hidden: args.get("hidden")?,
    };
    let (chat_id, p) = (&chat_id, &p);
    run(
        ctx.state(),
        &args,
        "edit_forum_topic",
        false,
        |c| async move {
            let target = match c.validate("chat_id", chat_id).await {
                Ok(t) => t,
                Err(reply) => return reply,
            };
            if p.title.is_none()
                && p.icon_emoji_id.is_none()
                && p.closed.is_none()
                && p.hidden.is_none()
            {
                return "Error: Nothing to change: pass title, icon_emoji_id, closed or hidden."
                    .into();
            }
            let entity = match c.resolve(&target, true).await {
                Ok(e) => e,
                Err(e) => return fail_reply(c.tool, &e),
            };
            if let Some(err) = forum_supergroup_error(&entity) {
                return err.into();
            }
            let title = p
                .title
                .as_deref()
                .map(|t| sanitize_user_content(Some(t), 128, false));
            let res = async {
                let peer = entity.input_peer().ok_or(Fail::Generic)?;
                let topic_id = to_i32(p.topic_id).ok_or(Fail::Generic)?;
                let edit =
                    |title, icon_emoji_id, closed, hidden| functions::messages::EditForumTopic {
                        peer: peer.clone(),
                        topic_id,
                        title,
                        icon_emoji_id,
                        closed,
                        hidden,
                    };
                // Telegram wants closing and hiding in requests of their own
                // (TOPIC_CLOSE_SEPARATELY, TOPIC_HIDE_SEPARATELY).
                if title.is_some() || p.icon_emoji_id.is_some() {
                    c.acc
                        .client
                        .invoke(&edit(title.clone(), p.icon_emoji_id, None, None))
                        .await?;
                }
                if p.closed.is_some() {
                    c.acc
                        .client
                        .invoke(&edit(None, None, p.closed, None))
                        .await?;
                }
                if p.hidden.is_some() {
                    c.acc
                        .client
                        .invoke(&edit(None, None, None, p.hidden))
                        .await?;
                }
                Ok::<_, Fail>(())
            }
            .await;
            if let Err(e) = res {
                return fail_reply(c.tool, &e);
            }
            let mut record = Map::new();
            record.insert("chat_id".into(), json!(marked_id(&entity)));
            record.insert("topic_id".into(), json!(p.topic_id));
            if let Some(t) = title {
                record.insert("title".into(), json!(t));
            }
            if let Some(v) = p.icon_emoji_id {
                record.insert("icon_emoji_id".into(), json!(v));
            }
            if let Some(v) = p.closed {
                record.insert("closed".into(), json!(v));
            }
            if let Some(v) = p.hidden {
                record.insert("hidden".into(), json!(v));
            }
            format_tool_result(vec![Value::Object(record)], None)
        },
    )
    .await
}

async fn delete_forum_topic(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let topic_id: i64 = args.get("topic_id")?;
    let chat_id = &chat_id;
    run(
        ctx.state(),
        &args,
        "delete_forum_topic",
        false,
        |c| async move {
            let (_, entity) = match chat_entity(&c, chat_id).await {
                Ok(x) => x,
                Err(reply) => return reply,
            };
            if let Some(err) = forum_supergroup_error(&entity) {
                return err.into();
            }
            let res = async {
                let peer = entity.input_peer().ok_or(Fail::Generic)?;
                let top = to_i32(topic_id).ok_or(Fail::Generic)?;
                let mut batches = 0u32;
                while batches < DELETE_TOPIC_MAX_BATCHES {
                    let r = c
                        .acc
                        .client
                        .invoke(&functions::messages::DeleteTopicHistory {
                            peer: peer.clone(),
                            top_msg_id: top,
                        })
                        .await?;
                    batches += 1;
                    let offset = match r {
                        enums::messages::AffectedHistory::AffectedHistory(r) => r.offset,
                        _ => 0,
                    };
                    if offset == 0 {
                        return Ok::<_, Fail>(Some(batches));
                    }
                }
                Ok(None)
            }
            .await;
            match res {
                Ok(Some(batches)) => format_tool_result(
                    vec![json!({
                        "chat_id": marked_id(&entity),
                        "topic_id": topic_id,
                        "deleted": true,
                        "batches": batches,
                    })],
                    None,
                ),
                Ok(None) => format!(
                    "Topic {topic_id} is still being deleted after {DELETE_TOPIC_MAX_BATCHES} \
                 batches; call delete_forum_topic again to continue."
                ),
                Err(e) => fail_reply(c.tool, &e),
            }
        },
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// Common chats, read receipts, message links
// ---------------------------------------------------------------------------------------------

async fn get_common_chats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let user_id = raw_arg(&args, "user_id");
    let limit: i64 = args.get("limit")?;
    let max_id: i64 = args.get("max_id")?;
    let user_id = &user_id;
    run(
        ctx.state(),
        &args,
        "get_common_chats",
        true,
        |c| async move {
            let target = match c.validate("user_id", user_id).await {
                Ok(t) => t,
                Err(reply) => return reply,
            };
            let res = async {
                let limit = i32::try_from(limit.clamp(1, 100)).unwrap_or(100);
                let entity = c.resolve(&target, false).await?;
                let user = entity
                    .input_peer()
                    .and_then(|p| input_user_of(&p))
                    .ok_or(Fail::Generic)?;
                let r = c
                    .acc
                    .client
                    .invoke(&functions::messages::GetCommonChats {
                        user_id: user,
                        max_id,
                        limit,
                    })
                    .await?;
                let chats: Vec<enums::Chat> = match r {
                    enums::messages::Chats::Chats(x) => x.chats,
                    enums::messages::Chats::Slice(x) => x.chats,
                    _ => Vec::new(),
                };
                Ok::<_, Fail>(chats)
            }
            .await;
            let mut chats = match res {
                Ok(c) => c,
                Err(e) => return fail_reply(c.tool, &e),
            };
            if c.policy_active() {
                chats.retain(|ch| {
                    let pe = policy_entity(&Entity::Chat(ch.clone()));
                    c.allowed(Some(ChatIdent::Int(chat_marked_id(ch))), Some(&pe))
                });
            }
            if chats.is_empty() {
                return format!("No common chats found with user {target}.");
            }
            let lines: Vec<String> = chats
                .iter()
                .map(|ch| {
                    let mut line = format!("Chat ID: {}", chat_marked_id(ch));
                    if let Some(t) = chat_title(ch).filter(|t| !t.is_empty()) {
                        let _ = write!(line, ", Title: {}", sanitize_name(t));
                    }
                    let _ = write!(line, ", Type: {}", chat_type_name(ch));
                    if let enums::Chat::Channel(x) = ch
                        && let Some(u) = x.username.as_deref().filter(|u| !u.is_empty())
                    {
                        let _ = write!(line, ", Username: @{u}");
                    }
                    line
                })
                .collect();
            lines.join("\n")
        },
    )
    .await
}

async fn get_message_read_by(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let message_id: i64 = args.get("message_id")?;
    let chat_id = &chat_id;
    run(
        ctx.state(),
        &args,
        "get_message_read_by",
        true,
        |c| async move {
            let (target, entity) = match chat_entity(&c, chat_id).await {
                Ok(x) => x,
                Err(reply) => return reply,
            };
            let (Some(peer), Some(msg_id)) = (entity.input_peer(), to_i32(message_id)) else {
                return generic_error(c.tool);
            };
            let res = c
                .acc
                .client
                .invoke(&functions::messages::GetMessageReadParticipants { peer, msg_id })
                .await;
            let readers = match res {
                Ok(r) => r,
                Err(e) => {
                    let e = ResolveError::from(e);
                    return if rpc_is(&e, "MsgTooOldError") {
                        format!(
                            "Read receipts unavailable for message {message_id} in chat {target}: \
                         message is too old or read receipts are disabled."
                        )
                    } else if rpc_is(&e, "ChatAdminRequiredError") {
                        format!(
                            "Cannot read receipts for message {message_id} in chat {target}: admin \
                         rights are required."
                        )
                    } else if rpc_is(&e, "UserNotParticipantError") {
                        format!(
                            "Cannot read receipts for message {message_id} in chat {target}: you \
                         are not a participant of this chat."
                        )
                    } else if rpc_is(&e, "PeerIdInvalidError") {
                        format!(
                            "Error: Read receipts exist only in groups; {target} is not a group."
                        )
                    } else {
                        error_reply(c.tool, &e)
                    };
                }
            };
            if readers.is_empty() {
                return format!(
                    "No read receipts available for message {message_id} in chat {target}."
                );
            }
            let read_by: Vec<Value> = readers
                .iter()
                .filter_map(|r| match r {
                    enums::ReadParticipantDate::ReadParticipantDate(r) => {
                        Some(json!({"user_id": r.user_id, "read_at": date_value(r.date)}))
                    }
                    _ => None,
                })
                .collect();
            let count = read_by.len();
            let payload = json!({
                "chat_id": target.to_string(),
                "message_id": message_id,
                "read_by": read_by,
                "count": count,
            });
            jsonfmt::dumps_indent2(&payload).unwrap_or_default()
        },
    )
    .await
}

async fn get_message_link(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let chat_id = raw_arg(&args, "chat_id");
    let message_id: i64 = args.get("message_id")?;
    let thread: bool = args.get("thread")?;
    let chat_id = &chat_id;
    run(
        ctx.state(),
        &args,
        "get_message_link",
        true,
        |c| async move {
            let (target, entity) = match chat_entity(&c, chat_id).await {
                Ok(x) => x,
                Err(reply) => return reply,
            };
            if as_channel(&entity).is_none() {
                return format!(
                    "Cannot export message link for this entity type ({}). Message links are only \
                 available for channels and supergroups.",
                    class_name(&entity)
                );
            }
            let (Some(channel), Some(id)) = (input_channel(&entity), to_i32(message_id)) else {
                return generic_error(c.tool);
            };
            let res = c
                .acc
                .client
                .invoke(&functions::channels::ExportMessageLink {
                    grouped: false,
                    thread,
                    channel,
                    id,
                })
                .await;
            let link = match res {
                Ok(enums::ExportedMessageLink::ExportedMessageLink(l)) => l,
                Ok(_) => {
                    return format!(
                        "Could not export link for message {message_id} in chat {target}."
                    );
                }
                Err(e) => return error_reply(c.tool, &e.into()),
            };
            if link.link.is_empty() {
                return format!("Could not export link for message {message_id} in chat {target}.");
            }
            let mut out = format!("Link: {}", link.link);
            if !link.html.is_empty() {
                let _ = write!(out, "\nHTML: {}", link.html);
            }
            out
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn normalizes_usernames() {
        assert_eq!(normalize_username(""), "");
        assert_eq!(normalize_username("  @durov "), "durov");
        assert_eq!(normalize_username("t.me/durov"), "durov");
        assert_eq!(normalize_username("https://t.me/durov/123"), "durov");
        assert_eq!(
            normalize_username("HTTPS://WWW.Telegram.ME/durov/"),
            "durov"
        );
        assert_eq!(normalize_username("https://t.me/s/durov/5?x=1"), "durov");
        assert_eq!(normalize_username("t.me/durov?start=1"), "durov");
        assert_eq!(
            normalize_username("https://t.me/joinchat/abc"),
            "joinchat/abc"
        );
        assert_eq!(normalize_username("https://t.me/abc"), "abc");
        assert_eq!(
            normalize_username("https://t.me/durov/12/34"),
            "durov/12/34"
        );
        assert_eq!(normalize_username("@durov/"), "durov");
    }

    #[test]
    fn slices() {
        assert_eq!(char_slice(10, 0, 20), 0..10);
        assert_eq!(char_slice(10, -20, 0), 0..0);
        assert_eq!(char_slice(10, 5, 3), 5..5);
        assert_eq!(char_slice(10, -3, -1), 7..9);
    }

    fn service(id: i32, action: enums::MessageAction) -> enums::Message {
        let v = types::MessageService {
            out: true,
            mentioned: false,
            media_unread: false,
            reactions_are_possible: false,
            silent: false,
            post: false,
            legacy: false,
            id,
            from_id: None,
            peer_id: enums::Peer::Channel(Box::new(types::PeerChannel { channel_id: 1 })),
            saved_peer_id: None,
            reply_to: None,
            date: 1_700_000_000,
            action,
            reactions: None,
            ttl_period: None,
        };
        enums::Message::Service(Box::new(v))
    }

    #[test]
    fn topics_and_snapshots() {
        let general = service(7, enums::MessageAction::Empty);
        assert_eq!(message_topic_id(&general), Some(1));
        let created = service(
            9,
            enums::MessageAction::TopicCreate(Box::new(types::MessageActionTopicCreate {
                title_missing: false,
                title: "t".into(),
                icon_color: 0,
                icon_emoji_id: None,
            })),
        );
        assert_eq!(message_topic_id(&created), Some(9));
        assert_eq!(
            message_snapshot(Some(&general)),
            Some(json!({"id": 7, "date": "2023-11-14T22:13:20Z", "out": true}))
        );
        let topics: BTreeSet<WideInt> = [WideInt::Small(9)].into_iter().collect();
        assert!(in_allowed_topics(&created, Some(&topics)));
        assert!(!in_allowed_topics(&general, Some(&topics)));
        assert!(in_allowed_topics(&general, None));
    }

    #[test]
    fn rich_text_walk() {
        let plain = |s: &str| PrettyValue::Object {
            name: "TextPlain",
            fields: vec![("text", PrettyValue::Str(s.into()))],
        };
        let para = PrettyValue::Object {
            name: "PageBlockParagraph",
            fields: vec![(
                "text",
                PrettyValue::Object {
                    name: "TextConcat",
                    fields: vec![("texts", PrettyValue::List(vec![plain(" a"), plain("b ")]))],
                },
            )],
        };
        assert_eq!(page_lines(&para), vec!["ab".to_owned()]);
        let row = PrettyValue::Object {
            name: "PageTableRow",
            fields: vec![(
                "cells",
                PrettyValue::List(vec![
                    PrettyValue::Object {
                        name: "PageTableCell",
                        fields: vec![("text", plain("x"))],
                    },
                    PrettyValue::Object {
                        name: "PageTableCell",
                        fields: vec![("text", PrettyValue::None)],
                    },
                    PrettyValue::Object {
                        name: "PageTableCell",
                        fields: vec![("text", plain("y"))],
                    },
                ]),
            )],
        };
        assert_eq!(page_lines(&row), vec!["x | y".to_owned()]);
        assert_eq!(
            page_lines(&PrettyValue::Str("title".into())),
            Vec::<String>::new()
        );
    }
}
