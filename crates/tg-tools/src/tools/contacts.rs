//! Contact tools: listing, searching, adding and deleting contacts, blocking, phone lookups
//! and contact aliases.

use std::fs::{self, File, OpenOptions};
use std::hash::BuildHasher as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tg_client::{CallOpts, DialogParams, Entity, IterParams, PeerRef, ResolveError};
use tg_core::aliases::{AliasRecord, AliasStoreError, alias_key, apply_alias, is_handle_like};
use tg_core::errors::{CodePrefix, ErrorCategory, Failure, format_error};
use tg_core::format::{LinkEntity, LinkKind, format_entity, link_metadata_dict, person_name};
use tg_core::ids::Entity as CoreEntity;
use tg_core::policy::{
    BLOCKLIST_REDACTED_RESPONSE, ChatIdent, ChatKey, PolicyAction, parse_chat_list,
};
use tg_core::sanitize::{
    DEFAULT_MAX_LENGTH, format_tool_result, sanitize_name, sanitize_user_content,
};
use tg_core::{json as jsonfmt, strconv, time as time_text};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use crate::app::{
    App, Target, account_arg, core_entity, entity_type, error_reply, resolve_entity,
    validate_target, with_account,
};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("list_contacts", list_contacts)?;
    reg.register("search_contacts", search_contacts)?;
    reg.register("get_contact_ids", get_contact_ids)?;
    reg.register("get_direct_chat_by_contact", get_direct_chat_by_contact)?;
    reg.register("get_contact_chats", get_contact_chats)?;
    reg.register("get_last_interaction", get_last_interaction)?;
    reg.register("resolve_phone", resolve_phone)?;
    reg.register("add_contact", add_contact)?;
    reg.register("delete_contact", delete_contact)?;
    reg.register("block_user", block_user)?;
    reg.register("unblock_user", unblock_user)?;
    reg.register("import_contacts", import_contacts)?;
    reg.register("export_contacts", export_contacts)?;
    reg.register("get_blocked_users", get_blocked_users)?;
    reg.register("send_contact", send_contact)?;
    reg.register("set_contact_alias", set_contact_alias)?;
    reg.register("list_contact_aliases", list_contact_aliases)?;
    reg.register("delete_contact_alias", delete_contact_alias)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared helpers

/// The logged error reply for a client request failure.
fn rpc_reply(tool: &str, e: tg_client::Error) -> String {
    error_reply(tool, &ResolveError::Rpc(e))
}

/// The logged error reply for a client request failure, with a category code prefix.
fn rpc_reply_prefixed(tool: &str, e: &ResolveError, prefix: ErrorCategory) -> String {
    crate::app::error_reply_full(tool, e, CodePrefix::Category(prefix), None)
}

/// The generic error reply for a failure that is not a Telegram error (a bad value, an I/O
/// error).
fn other_reply(tool: &str) -> String {
    format_error(tool, &Failure::Other, CodePrefix::Auto, None, |_, _| {
        String::new()
    })
    .text
}

/// The core view of a user, for formatting and policy checks.
fn user_core(u: &types::User) -> CoreEntity {
    CoreEntity {
        id: u.id,
        first_name: u.first_name.clone(),
        last_name: u.last_name.clone(),
        username: u.username.clone(),
        phone: u.phone.clone(),
        deleted: u.deleted,
        ..CoreEntity::default()
    }
}

/// The display name of a user.
fn user_person_name(u: &types::User) -> String {
    person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted)
}

/// The full users of a list (`userEmpty` has nothing to show).
fn full_users(users: &[enums::User]) -> impl Iterator<Item = &types::User> {
    users.iter().filter_map(|u| match u {
        enums::User::User(u) => Some(u.as_ref()),
        _ => None,
    })
}

/// Whether the policy lets a read reach the chat.
fn allowed(app: &App, ident: Option<ChatIdent<'_>>, entity: Option<&CoreEntity>) -> bool {
    app.policy.is_allowed(ident, entity, PolicyAction::Read)
}

/// The records of the contacts the policy allows: id, name, username and phone.
fn contact_records(app: &App, users: &[enums::User]) -> Vec<Value> {
    let mut records = Vec::new();
    for user in full_users(users) {
        let core = user_core(user);
        if !allowed(app, Some(ChatIdent::Int(core.marked_id())), Some(&core)) {
            continue;
        }
        let mut record = Map::new();
        record.insert("id".into(), json!(user.id));
        record.insert("name".into(), json!(sanitize_name(&user_person_name(user))));
        if let Some(username) = user.username.as_deref().filter(|u| !u.is_empty()) {
            record.insert("username".into(), json!(username));
        }
        if let Some(phone) = user.phone.as_deref().filter(|p| !p.is_empty()) {
            record.insert("phone".into(), json!(phone));
        }
        records.push(Value::Object(record));
    }
    records
}

/// Whether the blocklist names any chat by username; read from the environment on every call.
fn blocklist_has_usernames() -> bool {
    let raw = std::env::var("TELEGRAM_BLOCKED_CHAT_IDS").ok();
    parse_chat_list(raw.as_deref(), false)
        .keys
        .is_some_and(|keys| keys.iter().any(|k| matches!(k, ChatKey::Name(_))))
}

/// Whether the policy lets a contact id be shown; resolves the user first when usernames matter.
async fn contact_id_is_visible(app: &App, acc: &Account, id: i64, resolve: bool) -> bool {
    let mut entity = None;
    if resolve && let Ok(e) = resolve_entity(acc, &Target::Id(id)).await {
        entity = Some(core_entity(&e));
    }
    allowed(app, Some(ChatIdent::Int(id)), entity.as_ref())
}

/// The users of `contacts.getContacts(hash=0)`, or `None` for `contactsNotModified`.
async fn get_contacts(acc: &Account) -> Result<Option<Vec<enums::User>>, tg_client::Error> {
    let result = acc
        .client
        .invoke(&functions::contacts::GetContacts { hash: 0 })
        .await?;
    Ok(match result {
        enums::contacts::Contacts::Contacts(c) => Some(c.users),
        _ => None,
    })
}

/// Every dialog, or none for a bot (`BOT_METHOD_INVALID`).
async fn all_dialogs(acc: &Account) -> Result<Vec<tg_client::Dialog>, ResolveError> {
    let dialogs = match acc.client.iter_dialogs(DialogParams::default()).await {
        Ok(it) => it.collect().await,
        Err(e) => Err(e),
    };
    match dialogs {
        Err(ResolveError::Rpc(tg_client::Error::Rpc(r))) if r.message == "BOT_METHOD_INVALID" => {
            Ok(Vec::new())
        }
        other => other,
    }
}

/// The private dialog with a user, if there is one.
fn private_dialog(dialogs: &[tg_client::Dialog], user_id: i64) -> Option<&tg_client::Dialog> {
    dialogs
        .iter()
        .find(|d| matches!(&d.entity, Entity::User(u) if u.id == user_id))
}

/// How a target argument appears as a JSON value (`contact_id` in metadata): the id for an
/// integer or alias, the string otherwise.
fn target_json(target: &Target) -> Value {
    match target {
        Target::Id(id) | Target::Alias { id, .. } => json!(id),
        Target::Handle(h) => json!(h),
    }
}

/// `{"results": value}` for a reply that carries one object, not a list.
fn object_result(value: Value) -> String {
    let mut payload = Map::new();
    payload.insert("results".into(), value);
    jsonfmt::dumps_value(&Value::Object(payload))
}

/// Whether a JSON value counts as set: not null, false, zero, or empty.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The input user of a resolved entity, `None` for a chat.
fn input_user(e: &Entity) -> Option<enums::InputUser> {
    e.input_peer()
        .as_ref()
        .and_then(tg_client::entity::input_user_of)
}

/// A non-negative random 63-bit id for sends.
fn send_random_id() -> i64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let h = std::hash::RandomState::new().hash_one((nanos, std::process::id()));
    i64::from_le_bytes(h.to_le_bytes()) & i64::MAX
}

/// The id of a message, whatever its kind.
fn message_id(m: &enums::Message) -> Option<i32> {
    match m {
        enums::Message::Empty(m) => Some(m.id),
        enums::Message::Message(m) => Some(m.id),
        enums::Message::Service(m) => Some(m.id),
        _ => None,
    }
}

/// The id of the first message a send returned in its updates, if any.
fn first_sent_message_id(result: &enums::Updates) -> Option<i32> {
    let updates = match result {
        enums::Updates::UpdateShortSentMessage(u) => return Some(u.id),
        enums::Updates::UpdateShortMessage(u) => return Some(u.id),
        enums::Updates::UpdateShortChatMessage(u) => return Some(u.id),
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
            enums::Update::QuickReplyMessage(u) => &u.message,
            enums::Update::BotNewBusinessMessage(u) => &u.message,
            enums::Update::BotEditBusinessMessage(u) => &u.message,
            _ => continue,
        };
        if let Some(id) = message_id(msg) {
            return Some(id);
        }
    }
    None
}

/// Appends a `MessageIDs: [id]` line (`[null]` when unknown) to a reply text.
fn append_first_sent_message_id(text: &str, result: &enums::Updates) -> String {
    let ids = json!([first_sent_message_id(result)]);
    format!("{text}\nMessageIDs: {}", jsonfmt::dumps_value(&ids))
}

/// The link entities of a message, for `get_link_metadata`.
fn link_entities(entities: &[enums::MessageEntity]) -> Vec<LinkEntity<'_>> {
    entities
        .iter()
        .filter_map(|e| {
            let (offset, length, kind) = match e {
                enums::MessageEntity::TextUrl(t) => (t.offset, t.length, LinkKind::TextUrl(&t.url)),
                enums::MessageEntity::Url(t) => (t.offset, t.length, LinkKind::Url),
                enums::MessageEntity::MentionName(t) => {
                    (t.offset, t.length, LinkKind::MentionName(Some(t.user_id)))
                }
                enums::MessageEntity::InputMessageEntityMentionName(t) => {
                    let id = match &t.user_id {
                        enums::InputUser::InputUser(u) => Some(u.user_id),
                        _ => None,
                    };
                    (t.offset, t.length, LinkKind::MentionName(id))
                }
                _ => return None,
            };
            Some(LinkEntity {
                offset: i64::from(offset),
                length: i64::from(length),
                kind,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Tools

async fn list_contacts(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "list_contacts";
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| async move {
        let users = match get_contacts(&acc).await {
            Ok(Some(users)) => users,
            Ok(None) => return Ok(other_reply(TOOL)),
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        if users.is_empty() {
            return Ok("No contacts found.".to_owned());
        }
        Ok(format_tool_result(contact_records(app, &users), None))
    })
    .await
}

async fn search_contacts(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "search_contacts";
    let app = ctx.state();
    let query: String = args.get("query")?;
    let query = &query;
    with_account(app, account_arg(&args), true, |acc| async move {
        let exact_key = alias_key(query);
        let aliases = app.load_aliases();
        let alias_records: Vec<(i64, Value)> =
            tg_core::aliases::match_aliases(query, &aliases, app.fuzzy)
                .into_iter()
                .map(|(alias, record)| {
                    let mut r = Map::new();
                    r.insert("alias".into(), json!(alias));
                    r.insert("id".into(), json!(record.id()));
                    r.insert("name".into(), record.name_value());
                    r.insert("favorite".into(), json!(true));
                    let kind = if alias == exact_key {
                        "exact"
                    } else {
                        "similar"
                    };
                    r.insert("match".into(), json!(kind));
                    (record.id(), Value::Object(r))
                })
                .collect();
        let req = functions::contacts::Search {
            broadcasts: false,
            bots: false,
            q: query.clone(),
            limit: 50,
        };
        let users = match acc.client.invoke(&req).await {
            Ok(enums::contacts::Found::Found(f)) => f.users,
            Ok(_) => return Ok(other_reply(TOOL)),
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        if users.is_empty() && alias_records.is_empty() {
            return Ok(format!("No contacts found matching '{query}'."));
        }
        let mut records = Vec::new();
        let resolve = blocklist_has_usernames();
        for (id, record) in alias_records {
            if contact_id_is_visible(app, &acc, id, resolve).await {
                records.push(record);
            }
        }
        records.extend(contact_records(app, &users));
        Ok(format_tool_result(records, None))
    })
    .await
}

async fn get_contact_ids(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_contact_ids";
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| async move {
        let ids = match contact_ids(&acc.client).await {
            Ok(ids) => ids,
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        if ids.is_empty() {
            return Ok("No contact IDs found.".to_owned());
        }
        let resolve = blocklist_has_usernames();
        let mut visible = Vec::new();
        for id in ids {
            if contact_id_is_visible(app, &acc, id, resolve).await {
                visible.push(id.to_string());
            }
        }
        Ok(if visible.is_empty() {
            "No contact IDs found.".to_owned()
        } else {
            format!("Contact IDs: {}", visible.join(", "))
        })
    })
    .await
}

/// `contacts.getContactIDs`. The schema declares `Vector<int>`, but Telegram answers with
/// 64-bit ids now that user ids outgrew 32 bits; both widths are read.
async fn contact_ids(client: &crate::runtime::TgClient) -> Result<Vec<i64>, tg_client::Error> {
    use tl_api::runtime::{Identifiable as _, Serializable as _};
    let req = functions::contacts::GetContactIDs { hash: 0 };
    let bytes = client
        .invoke_raw(
            functions::contacts::GetContactIDs::CONSTRUCTOR_ID,
            req.to_bytes(),
            CallOpts::default(),
        )
        .await?;
    parse_id_vector(&bytes).ok_or_else(|| {
        tg_client::Error::Decode(format!(
            "contacts.getContactIDs: {} bytes are not a vector of ids",
            bytes.len()
        ))
    })
}

/// A TL `Vector` of 32- or 64-bit integers, told apart by its length.
fn parse_id_vector(bytes: &[u8]) -> Option<Vec<i64>> {
    const VECTOR_ID: u32 = 0x1cb5_c415;
    let word = |at: usize| -> Option<[u8; 4]> { bytes.get(at..at + 4)?.try_into().ok() };
    if u32::from_le_bytes(word(0)?) != VECTOR_ID {
        return None;
    }
    let count = usize::try_from(u32::from_le_bytes(word(4)?)).ok()?;
    let body = bytes.get(8..)?;
    if body.len() == count.checked_mul(8)? {
        Some(
            body.as_chunks::<8>()
                .0
                .iter()
                .map(|c| i64::from_le_bytes(*c))
                .collect(),
        )
    } else if body.len() == count.checked_mul(4)? {
        Some(
            body.as_chunks::<4>()
                .0
                .iter()
                .map(|c| i64::from(i32::from_le_bytes(*c)))
                .collect(),
        )
    } else {
        None
    }
}

async fn get_direct_chat_by_contact(
    ctx: ToolContext<App>,
    args: Args,
) -> Result<String, ToolError> {
    const TOOL: &str = "get_direct_chat_by_contact";
    let app = ctx.state();
    let query: String = args.get("contact_query")?;
    let query = &query;
    with_account(app, account_arg(&args), true, |acc| async move {
        let users = match get_contacts(&acc).await {
            Ok(Some(users)) => users,
            Ok(None) => return Ok(other_reply(TOOL)),
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        let lowered = strconv::lower(query);
        let mut found: Vec<&types::User> = full_users(&users)
            .filter(|c| {
                let name = user_person_name(c);
                let username = c.username.as_deref().unwrap_or("");
                let phone = c.phone.as_deref().unwrap_or("");
                strconv::lower(&name).contains(&lowered)
                    || (!username.is_empty() && strconv::lower(username).contains(&lowered))
                    || (!phone.is_empty() && phone.contains(query.as_str()))
            })
            .collect();
        if app.policy.has_chat_policy() {
            found.retain(|c| {
                let core = user_core(c);
                allowed(app, Some(ChatIdent::Int(core.marked_id())), Some(&core))
            });
        }
        if found.is_empty() {
            return Ok(format!("No contacts found matching '{query}'."));
        }
        let dialogs = match all_dialogs(&acc).await {
            Ok(d) => d,
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        let mut records = Vec::new();
        for contact in &found {
            let contact_name = sanitize_name(&user_person_name(contact));
            if let Some(dialog) = private_dialog(&dialogs, contact.id) {
                let mut record = Map::new();
                record.insert("chat_id".into(), json!(dialog.id()));
                record.insert("contact".into(), json!(contact_name));
                if let Some(username) = contact.username.as_deref().filter(|u| !u.is_empty()) {
                    record.insert("username".into(), json!(username));
                }
                if dialog.unread_count() != 0 {
                    record.insert("unread".into(), json!(dialog.unread_count()));
                }
                records.push(Value::Object(record));
            }
        }
        if records.is_empty() {
            let names: Vec<String> = found
                .iter()
                .map(|c| sanitize_name(&user_person_name(c)))
                .collect();
            return Ok(format!(
                "Found contacts: {}, but no direct chats were found with them.",
                names.join(", ")
            ));
        }
        Ok(format_tool_result(records, None))
    })
    .await
}

/// The groups and channels shared with a user (`messages.getCommonChats`).
async fn common_chats(acc: &Account, user: enums::InputUser) -> Vec<enums::Chat> {
    let req = functions::messages::GetCommonChats {
        user_id: user,
        max_id: 0,
        limit: 100,
    };
    match acc.client.invoke(&req).await {
        Ok(enums::messages::Chats::Chats(c)) => c.chats,
        Ok(enums::messages::Chats::Slice(c)) => c.chats,
        Ok(_) | Err(_) => Vec::new(),
    }
}

async fn get_contact_chats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_contact_chats";
    let app = ctx.state();
    let raw = args.raw("contact_id").cloned().unwrap_or(Value::Null);
    let raw = &raw;
    with_account(app, account_arg(&args), true, |acc| async move {
        let target =
            match validate_target(app, Some(&acc), TOOL, "contact_id", raw, PolicyAction::Read)
                .await
            {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
        let contact = match resolve_entity(&acc, &target).await {
            Ok(e) => e,
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        let Entity::User(user) = &contact else {
            return Ok(format!("ID {target} is not a user/contact."));
        };
        let contact_name = sanitize_name(&user_person_name(user));
        let dialogs = match all_dialogs(&acc).await {
            Ok(d) => d,
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        let mut records = Vec::new();
        if let Some(dialog) = private_dialog(&dialogs, user.id) {
            let mut record = Map::new();
            record.insert("chat_id".into(), json!(dialog.id()));
            record.insert("type".into(), json!("Private"));
            if dialog.unread_count() != 0 {
                record.insert("unread".into(), json!(dialog.unread_count()));
            }
            records.push(Value::Object(record));
        }
        if let Some(input) = input_user(&contact) {
            for chat in common_chats(&acc, input).await {
                let entity = Entity::Chat(chat);
                let core = core_entity(&entity);
                let marked = core.marked_id();
                if app.policy.has_chat_policy()
                    && !allowed(app, Some(ChatIdent::Int(marked)), Some(&core))
                {
                    continue;
                }
                let title = core.title.as_deref().unwrap_or("");
                records.push(json!({
                    "chat_id": marked,
                    "title": sanitize_name(title),
                    "type": entity_type(&entity),
                }));
            }
        }
        if records.is_empty() {
            return Ok(format!(
                "No chats found with {contact_name} (ID: {target})."
            ));
        }
        let mut meta = Map::new();
        meta.insert("contact_name".into(), json!(contact_name));
        meta.insert("contact_id".into(), target_json(&target));
        Ok(format_tool_result(records, Some(meta)))
    })
    .await
}

async fn get_last_interaction(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_last_interaction";
    let app = ctx.state();
    let raw = args.raw("contact_id").cloned().unwrap_or(Value::Null);
    let raw = &raw;
    with_account(app, account_arg(&args), true, |acc| async move {
        let target =
            match validate_target(app, Some(&acc), TOOL, "contact_id", raw, PolicyAction::Read)
                .await
            {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
        let contact = match resolve_entity(&acc, &target).await {
            Ok(e) => e,
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        let Entity::User(user) = &contact else {
            return Ok(format!("ID {target} is not a user/contact."));
        };
        let contact_name = sanitize_name(&user_person_name(user));
        let params = IterParams {
            limit: Some(5),
            ..IterParams::default()
        };
        let messages = match acc
            .client
            .iter_messages(Some(PeerRef::Id(user.id)), params)
            .await
        {
            Ok(it) => it.collect().await,
            Err(e) => Err(e),
        };
        let messages = match messages {
            Ok(m) => m,
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        if messages.is_empty() {
            return Ok(format!(
                "No messages found with {contact_name} (ID: {target})."
            ));
        }
        let mut records = Vec::new();
        for msg in &messages {
            let text = msg.as_message().map(|m| m.message.as_str());
            let mut record = Map::new();
            record.insert(
                "date".into(),
                json!(time_text::isoformat_utc(i64::from(msg.date()))),
            );
            let from = if msg.out() {
                "You"
            } else {
                contact_name.as_str()
            };
            record.insert("from".into(), json!(from));
            record.insert(
                "text".into(),
                json!(sanitize_user_content(text, DEFAULT_MAX_LENGTH, false)),
            );
            let entities = msg
                .as_message()
                .and_then(|m| m.entities.as_deref())
                .unwrap_or(&[]);
            for (k, v) in link_metadata_dict(text, &link_entities(entities)) {
                record.insert(k, v);
            }
            records.push(Value::Object(record));
        }
        let mut meta = Map::new();
        meta.insert("contact_name".into(), json!(contact_name));
        meta.insert("contact_id".into(), target_json(&target));
        Ok(format_tool_result(records, Some(meta)))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// resolve_phone and its local limiter

const PHONE_MIN_DIGITS: usize = 7;
const PHONE_MAX_DIGITS: usize = 15;
const WINDOW_SECONDS: f64 = 24.0 * 60.0 * 60.0;
const MAX_PER_DAY_CEILING: i64 = 10_000;
const MAX_PER_DAY_LIMIT: usize = 10_000;
const MAX_PER_DAY_ENV: &str = "TELEGRAM_RESOLVE_PHONE_MAX_PER_DAY";
const MIN_INTERVAL_ENV: &str = "TELEGRAM_RESOLVE_PHONE_MIN_INTERVAL_SECONDS";
const STATE_FILE_ENV: &str = "TELEGRAM_RESOLVE_PHONE_STATE_FILE";

/// The digits of an E.164 number, or `None`.
fn normalize_phone(phone: &str) -> Option<String> {
    let cleaned: String = strconv::strip(phone)
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '(' | ')' | '.'))
        .collect();
    let digits = cleaned.strip_prefix('+')?;
    let len = digits.chars().count();
    let ok = (PHONE_MIN_DIGITS..=PHONE_MAX_DIGITS).contains(&len)
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0');
    ok.then(|| digits.to_owned())
}

/// The local limits on `resolve_phone` lookups.
#[derive(Debug, Clone, PartialEq)]
struct PhoneLimits {
    max_per_day: usize,
    min_interval: f64,
    state_file: Option<PathBuf>,
}

impl PhoneLimits {
    fn enabled(&self) -> bool {
        self.max_per_day > 0 || self.min_interval > 0.0
    }
}

/// The phone lookup limits from the raw environment values; `Err` is the configuration error
/// text.
fn phone_limits(
    raw_max: Option<&str>,
    raw_interval: Option<&str>,
    raw_state: Option<&str>,
) -> Result<PhoneLimits, String> {
    let raw_max = strconv::strip(raw_max.unwrap_or(""));
    let raw_interval = strconv::strip(raw_interval.unwrap_or(""));
    let raw_state = strconv::strip(raw_state.unwrap_or(""));
    let max_per_day = if raw_max.is_empty() {
        0
    } else {
        strconv::parse_int(raw_max)
            .and_then(|i| i.as_i64())
            .unwrap_or(-1)
    };
    let max_per_day = usize::try_from(max_per_day)
        .ok()
        .filter(|&m| m <= MAX_PER_DAY_LIMIT)
        .ok_or_else(|| {
            format!("{MAX_PER_DAY_ENV} must be a whole number from 0 to {MAX_PER_DAY_CEILING}.")
        })?;
    let min_interval = if raw_interval.is_empty() {
        0.0
    } else {
        strconv::parse_float(raw_interval).unwrap_or(-1.0)
    };
    if !(0.0..=WINDOW_SECONDS).contains(&min_interval) {
        return Err(format!(
            "{MIN_INTERVAL_ENV} must be a number of seconds from 0 to 86400."
        ));
    }
    Ok(PhoneLimits {
        max_per_day,
        min_interval,
        state_file: (!raw_state.is_empty()).then(|| PathBuf::from(raw_state)),
    })
}

/// The reply when the local limiter refuses a lookup.
fn phone_refusal(reason: &str, wait: f64) -> String {
    // Whole seconds, rounded up, at least one; a wait is at most one window long.
    #[allow(clippy::cast_possible_truncation)]
    let secs = (wait.ceil() as i64).max(1);
    format!(
        "Error: resolve_phone refused locally ({reason}); no request was sent to Telegram. \
         Retry in {secs} seconds, not sooner."
    )
}

/// Checks a lookup against the limits: the refusal, and the attempts to keep.
fn admit(attempts: &[f64], limits: &PhoneLimits, now: f64) -> (Option<String>, Vec<f64>) {
    let mut recent: Vec<f64> = attempts
        .iter()
        .filter(|&&t| now - t < WINDOW_SECONDS)
        .map(|&t| t.min(now))
        .collect();
    recent.sort_by(f64::total_cmp);
    let mut refusals: Vec<(f64, String)> = Vec::new();
    if limits.min_interval > 0.0
        && let Some(&last) = recent.last()
    {
        let reason = format!(
            "lookups are spaced {} s apart",
            strconv::format_g(limits.min_interval)
        );
        refusals.push((last + limits.min_interval - now, reason));
    }
    if limits.max_per_day > 0 && recent.len() >= limits.max_per_day {
        let oldest = recent
            .get(recent.len() - limits.max_per_day)
            .copied()
            .unwrap_or(now);
        let reason = format!(
            "the limit of {} lookups per 24 h is used up",
            limits.max_per_day
        );
        refusals.push((oldest + WINDOW_SECONDS - now, reason));
    }
    let (wait, reason) = refusals
        .into_iter()
        .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .unwrap_or((0.0, String::new()));
    if wait > 0.0 {
        return (Some(phone_refusal(&reason, wait)), recent);
    }
    recent.push(now);
    let keep = limits.max_per_day.max(1);
    let start = recent.len().saturating_sub(keep);
    (None, recent.split_off(start))
}

/// Why the state file could not be used.
enum StateError {
    Unreadable,
    Io,
}

impl From<io::Error> for StateError {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

/// The recorded lookup times from the state file (none when it does not exist).
fn load_attempts(path: &Path) -> Result<Vec<f64>, StateError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let text = String::from_utf8(bytes).map_err(|_| StateError::Unreadable)?;
    let raw: Value = serde_json::from_str(&text).map_err(|_| StateError::Unreadable)?;
    let Some(Value::Array(items)) = raw.as_object().and_then(|o| o.get("attempts")) else {
        return Err(StateError::Unreadable);
    };
    if items.len() > MAX_PER_DAY_LIMIT {
        return Err(StateError::Unreadable);
    }
    items
        .iter()
        .map(|v| match v {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            _ => None,
        })
        .collect::<Option<Vec<f64>>>()
        .ok_or(StateError::Unreadable)
}

/// Saves the lookup times: a fresh 0600 file in the same directory, then a rename.
fn save_attempts(path: &Path, attempts: &[f64]) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let text = jsonfmt::dumps_value(&json!({ "attempts": attempts }));
    let mut attempt = 0u64;
    let (tmp, mut file) = loop {
        let token = std::hash::RandomState::new().hash_one((attempt, std::process::id()));
        let tmp = parent.join(format!("{name}.{token:x}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    };
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// The in-memory attempts when no state file is configured (one list for the process).
static PHONE_ATTEMPTS: Mutex<Vec<f64>> = Mutex::new(Vec::new());

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Asks the local limiter for a lookup: `None` admits it (and records it).
fn reserve_phone_lookup() -> Option<String> {
    let env = |k: &str| std::env::var(k).ok();
    let limits = match phone_limits(
        env(MAX_PER_DAY_ENV).as_deref(),
        env(MIN_INTERVAL_ENV).as_deref(),
        env(STATE_FILE_ENV).as_deref(),
    ) {
        Ok(l) => l,
        Err(e) => {
            return Some(format!(
                "Error: resolve_phone is disabled until the configuration is fixed: {e}"
            ));
        }
    };
    if !limits.enabled() {
        return None;
    }
    let Some(path) = limits.state_file.clone() else {
        let mut attempts = PHONE_ATTEMPTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (refusal, kept) = admit(&attempts, &limits, now_seconds());
        *attempts = kept;
        return refusal;
    };
    match reserve_in_file(&path, &limits) {
        Ok(refusal) => refusal,
        Err(StateError::Unreadable) => Some(format!(
            "Error: resolve_phone refused: the file in {STATE_FILE_ENV} is not valid lookup \
             state, so the remaining budget is unknown. Fix or delete the file (deleting it \
             resets the count)."
        )),
        Err(StateError::Io) => Some(format!(
            "Error: resolve_phone refused: the file in {STATE_FILE_ENV} cannot be read or \
             written, so this lookup could not be counted."
        )),
    }
}

/// Admits and records a lookup in the state file, under an exclusive lock on `<path>.lock`.
fn reserve_in_file(path: &Path, limits: &PhoneLimits) -> Result<Option<String>, StateError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let lock: File = opts.open(PathBuf::from(lock_path))?;
    lock.lock()?;
    let loaded = load_attempts(path)?;
    let (refusal, kept) = admit(&loaded, limits, now_seconds());
    if kept != loaded {
        save_attempts(path, &kept)?;
    }
    drop(lock);
    Ok(refusal)
}

async fn resolve_phone(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "resolve_phone";
    let app = ctx.state();
    let phone: String = args.get("phone")?;
    let phone = &phone;
    with_account(app, account_arg(&args), false, |acc| async move {
        let Some(digits) = normalize_phone(phone) else {
            return Ok(format!(
                "Error: phone must be an international number starting with + and the country \
                 code (not 0), {PHONE_MIN_DIGITS} to {PHONE_MAX_DIGITS} digits in total."
            ));
        };
        if let Some(refusal) = reserve_phone_lookup() {
            return Ok(refusal);
        }
        // A FloodWait must come back to the caller: a silent sleep and retry would be a
        // second, uncounted lookup.
        let opts = CallOpts {
            flood_sleep_threshold: Some(Duration::ZERO),
            ..CallOpts::default()
        };
        let req = functions::contacts::ResolvePhone { phone: digits };
        let result = match acc.client.invoke_with(&req, opts).await {
            Ok(r) => r,
            Err(tg_client::Error::Rpc(r)) if r.message == "PHONE_NOT_OCCUPIED" => {
                return Ok(
                    "No Telegram user found for this number, or the owner's privacy \
                           settings hide it from phone lookups."
                        .to_owned(),
                );
            }
            Err(tg_client::Error::Rpc(r)) if r.message == "PHONE_NUMBER_INVALID" => {
                return Ok(
                    "Error: Telegram rejected this phone number as invalid. Pass it in \
                           international format with the country code."
                        .to_owned(),
                );
            }
            Err(e) => {
                return Ok(rpc_reply_prefixed(
                    TOOL,
                    &ResolveError::Rpc(e),
                    ErrorCategory::Contact,
                ));
            }
        };
        let enums::contacts::ResolvedPeer::ResolvedPeer(peer) = &result else {
            return Ok(other_reply(TOOL));
        };
        if app.policy.has_chat_policy() {
            let users = peer.users.iter().filter_map(|u| match u {
                enums::User::User(u) => Some(Entity::User(u.clone())),
                _ => None,
            });
            let chats = peer.chats.iter().map(|c| Entity::Chat(c.clone()));
            for entity in users.chain(chats) {
                let core = core_entity(&entity);
                if !allowed(app, Some(ChatIdent::Int(core.marked_id())), Some(&core)) {
                    return Ok("No contact found.".to_owned());
                }
            }
        }
        Ok(tl_api::runtime::TlReflect::reflect(&result).pretty())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Writing tools

async fn add_contact(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "add_contact";
    let app = ctx.state();
    let phone: Option<String> = args.get("phone")?;
    let username: Option<String> = args.get("username")?;
    let first_name: String = args.get("first_name")?;
    let last_name: String = args.get("last_name")?;
    let (phone, username, first_name, last_name) = (
        phone.unwrap_or_default(),
        username.unwrap_or_default(),
        &first_name,
        &last_name,
    );
    let (phone, username) = (&phone, &username);
    with_account(app, account_arg(&args), false, |acc| async move {
        if phone.is_empty() && username.is_empty() {
            return Ok("Error: Either phone or username must be provided.".to_owned());
        }
        if !username.is_empty() {
            let clean = username.trim_start_matches('@');
            if clean.is_empty() {
                return Ok("Error: Username cannot be empty.".to_owned());
            }
            let req = functions::contacts::ResolveUsername {
                username: clean.to_owned(),
                referer: None,
            };
            let resolved = match acc.client.invoke(&req).await {
                Ok(enums::contacts::ResolvedPeer::ResolvedPeer(r)) => r,
                Ok(_) => return Ok(other_reply(TOOL)),
                Err(e) => return Ok(rpc_reply(TOOL, e)),
            };
            let Some(first) = resolved.users.first() else {
                return Ok(format!("Error: User with username @{clean} not found."));
            };
            let enums::User::User(user) = first else {
                return Ok("Error: Resolved entity is not a user.".to_owned());
            };
            let req = functions::contacts::AddContact {
                add_phone_privacy_exception: false,
                id: enums::InputUser::InputUser(Box::new(types::InputUser {
                    user_id: user.id,
                    access_hash: user.access_hash.unwrap_or(0),
                })),
                first_name: first_name.clone(),
                last_name: last_name.clone(),
                phone: String::new(),
                note: None,
            };
            let result = match acc.client.invoke(&req).await {
                Ok(r) => r,
                Err(e) => return Ok(rpc_reply(TOOL, e)),
            };
            acc.client.feed_own_updates(&result);
            let has_updates = match &result {
                enums::Updates::Updates(u) => !u.updates.is_empty(),
                enums::Updates::Combined(u) => !u.updates.is_empty(),
                _ => false,
            };
            return Ok(if has_updates {
                format!("Contact {first_name} {last_name} (@{clean}) added successfully.")
            } else {
                format!(
                    "Contact {first_name} {last_name} (@{clean}) added successfully (no updates \
                     returned)."
                )
            });
        }
        let req = functions::contacts::ImportContacts {
            contacts: vec![phone_contact(0, phone, first_name, last_name)],
        };
        let result = match acc.client.invoke(&req).await {
            Ok(r) => r,
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        let enums::contacts::ImportedContacts::ImportedContacts(imported) = &result else {
            return Ok(other_reply(TOOL));
        };
        Ok(if imported.imported.is_empty() {
            format!(
                "Contact not added. Response: {}",
                tl_api::runtime::TlReflect::reflect(&result).pretty()
            )
        } else {
            format!("Contact {first_name} {last_name} added successfully.")
        })
    })
    .await
}

fn phone_contact(client_id: i64, phone: &str, first: &str, last: &str) -> enums::InputContact {
    enums::InputContact::InputPhoneContact(Box::new(types::InputPhoneContact {
        client_id,
        phone: phone.to_owned(),
        first_name: first.to_owned(),
        last_name: last.to_owned(),
        note: None,
    }))
}

/// The shared body of `delete_contact`, `block_user` and `unblock_user`.
#[derive(Clone, Copy)]
enum UserAction {
    Delete,
    Block,
    Unblock,
}

impl UserAction {
    fn tool(self) -> &'static str {
        match self {
            Self::Delete => "delete_contact",
            Self::Block => "block_user",
            Self::Unblock => "unblock_user",
        }
    }
}

async fn user_action(
    ctx: &ToolContext<App>,
    args: &Args,
    action: UserAction,
) -> Result<String, ToolError> {
    let tool = action.tool();
    let app = ctx.state();
    let raw = args.raw("user_id").cloned().unwrap_or(Value::Null);
    let raw = &raw;
    with_account(app, account_arg(args), false, |acc| async move {
        let target =
            match validate_target(app, Some(&acc), tool, "user_id", raw, PolicyAction::Write).await
            {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
        let entity = match resolve_entity(&acc, &target).await {
            Ok(e) => e,
            Err(e) => return Ok(error_reply(tool, &e)),
        };
        let result = match action {
            UserAction::Delete => {
                let Some(user) = input_user(&entity) else {
                    return Ok(other_reply(tool));
                };
                let req = functions::contacts::DeleteContacts { id: vec![user] };
                acc.client.invoke(&req).await.map(|u| {
                    acc.client.feed_own_updates(&u);
                })
            }
            UserAction::Block | UserAction::Unblock => {
                let Some(peer) = entity.input_peer() else {
                    return Ok(other_reply(tool));
                };
                if matches!(action, UserAction::Block) {
                    let req = functions::contacts::Block {
                        my_stories_from: false,
                        id: peer,
                    };
                    acc.client.invoke(&req).await.map(|_| ())
                } else {
                    let req = functions::contacts::Unblock {
                        my_stories_from: false,
                        id: peer,
                    };
                    acc.client.invoke(&req).await.map(|_| ())
                }
            }
        };
        if let Err(e) = result {
            return Ok(rpc_reply(tool, e));
        }
        Ok(match action {
            UserAction::Delete => format!("Contact with user ID {target} deleted."),
            UserAction::Block => format!("User {target} blocked."),
            UserAction::Unblock => format!("User {target} unblocked."),
        })
    })
    .await
}

async fn delete_contact(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    user_action(&ctx, &args, UserAction::Delete).await
}

async fn block_user(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    user_action(&ctx, &args, UserAction::Block).await
}

async fn unblock_user(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    user_action(&ctx, &args, UserAction::Unblock).await
}

async fn import_contacts(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "import_contacts";
    let app = ctx.state();
    let contacts: Vec<Value> = args.get("contacts")?;
    let contacts = &contacts;
    with_account(app, account_arg(&args), false, |acc| async move {
        let complete = contacts.iter().all(|c| {
            c.as_object().is_some_and(|o| {
                o.get("phone").is_some_and(truthy) && o.get("first_name").is_some_and(truthy)
            })
        });
        if !complete {
            return Ok(
                "Error: every contact needs a 'phone' and a 'first_name'; nothing was imported."
                    .to_owned(),
            );
        }
        let mut input = Vec::with_capacity(contacts.len());
        for (i, c) in contacts.iter().enumerate() {
            let field = |k: &str| c.get(k).and_then(Value::as_str);
            let last = match c.get("last_name") {
                Some(v) if truthy(v) => v.as_str(),
                _ => Some(""),
            };
            // A value that is not a string cannot be serialized.
            let (Some(phone), Some(first), Some(last)) =
                (field("phone"), field("first_name"), last)
            else {
                return Ok(other_reply(TOOL));
            };
            let client_id = i64::try_from(i).unwrap_or(i64::MAX);
            input.push(phone_contact(client_id, phone, first, last));
        }
        let req = functions::contacts::ImportContacts { contacts: input };
        match acc.client.invoke(&req).await {
            Ok(enums::contacts::ImportedContacts::ImportedContacts(r)) => {
                Ok(format!("Imported {} contacts.", r.imported.len()))
            }
            Ok(_) => Ok(other_reply(TOOL)),
            Err(e) => Ok(rpc_reply(TOOL, e)),
        }
    })
    .await
}

/// The formatted users as an indented JSON list, non-ASCII kept as is.
fn entity_list_json(users: &[enums::User]) -> String {
    let list: Vec<Value> = users
        .iter()
        .map(|u| match u {
            enums::User::User(u) => Value::Object(format_entity(&user_core(u))),
            enums::User::Empty(e) => Value::Object(format_entity(&CoreEntity {
                kind: tg_core::ids::EntityKind::UserEmpty,
                id: e.id,
                ..CoreEntity::default()
            })),
            _ => Value::Object(Map::new()),
        })
        .collect();
    jsonfmt::dumps_indent2(&Value::Array(list)).unwrap_or_default()
}

async fn export_contacts(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "export_contacts";
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| async move {
        Ok(match get_contacts(&acc).await {
            Ok(Some(users)) => entity_list_json(&users),
            Ok(None) => other_reply(TOOL),
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

async fn get_blocked_users(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_blocked_users";
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| async move {
        let req = functions::contacts::GetBlocked {
            my_stories_from: false,
            offset: 0,
            limit: 100,
        };
        Ok(match acc.client.invoke(&req).await {
            Ok(enums::contacts::Blocked::Blocked(b)) => entity_list_json(&b.users),
            Ok(enums::contacts::Blocked::Slice(b)) => entity_list_json(&b.users),
            Ok(_) => other_reply(TOOL),
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

async fn send_contact(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_contact";
    let app = ctx.state();
    let raw = args.raw("chat_id").cloned().unwrap_or(Value::Null);
    let phone_number: String = args.get("phone_number")?;
    let first_name: String = args.get("first_name")?;
    let last_name: String = args.get("last_name")?;
    let vcard: String = args.get("vcard")?;
    let topic_id: Option<i64> = args.get("topic_id")?;
    let silent: bool = args.get("silent")?;
    let (raw, phone_number, first_name, last_name, vcard) =
        (&raw, &phone_number, &first_name, &last_name, &vcard);
    with_account(app, account_arg(&args), false, |acc| async move {
        let target =
            match validate_target(app, Some(&acc), TOOL, "chat_id", raw, PolicyAction::Write).await
            {
                Ok(t) => t,
                Err(reply) => return Ok(reply),
            };
        // A blocklisted target is still acted on, but the reply is withheld, as for every write
        // tool.
        let policy = &app.policy;
        let mut redacted =
            policy.has_chat_policy() && policy.is_blocked(Some(target.ident()), None);
        let entity = match resolve_entity(&acc, &target).await {
            Ok(e) => e,
            Err(e) => return Ok(redact(redacted, error_reply(TOOL, &e))),
        };
        if policy.has_chat_policy() {
            let core = core_entity(&entity);
            redacted |= policy.is_blocked(Some(ChatIdent::Int(core.marked_id())), Some(&core));
        }
        let Some(peer) = entity.input_peer() else {
            return Ok(redact(redacted, other_reply(TOOL)));
        };
        let reply_to = match topic_id.filter(|&t| t != 0) {
            None => None,
            Some(t) => {
                // An id outside int32 cannot be serialized.
                let Ok(reply_to_msg_id) = i32::try_from(t) else {
                    return Ok(redact(redacted, other_reply(TOOL)));
                };
                Some(enums::InputReplyTo::Message(Box::new(
                    types::InputReplyToMessage {
                        reply_to_msg_id,
                        top_msg_id: None,
                        reply_to_peer_id: None,
                        quote_text: None,
                        quote_entities: None,
                        quote_offset: None,
                        monoforum_peer_id: None,
                        todo_item_id: None,
                        poll_option: None,
                        quote_rich: None,
                    },
                )))
            }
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
            media: enums::InputMedia::Contact(Box::new(types::InputMediaContact {
                phone_number: phone_number.clone(),
                first_name: first_name.clone(),
                last_name: last_name.clone(),
                vcard: vcard.clone(),
            })),
            message: String::new(),
            random_id: send_random_id(),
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
        let reply = match acc.client.invoke(&req).await {
            Ok(result) => {
                acc.client.feed_own_updates(&result);
                append_first_sent_message_id(&format!("Contact sent to chat {target}."), &result)
            }
            Err(e) => rpc_reply(TOOL, e),
        };
        Ok(redact(redacted, reply))
    })
    .await
}

/// The reply of a writing tool whose target turned out to be blocklisted.
fn redact(redacted: bool, reply: String) -> String {
    if redacted {
        BLOCKLIST_REDACTED_RESPONSE.to_owned()
    } else {
        reply
    }
}

// ---------------------------------------------------------------------------------------------
// Aliases

/// What resolving an alias target found.
enum AliasTarget {
    Found(Entity),
    /// The number names different peers as an id and as a phone.
    Ambiguous,
    /// Nothing found.
    NotFound,
}

/// Whether alias resolution skips over a resolution error (not found and the peer errors).
fn is_skippable(e: &ResolveError) -> bool {
    match e {
        ResolveError::NotFound(_) => true,
        ResolveError::Rpc(tg_client::Error::Rpc(r)) => {
            tg_core::errors::is_peer_error(r.code, &r.message)
        }
        ResolveError::Rpc(_) | ResolveError::Denied(_) | ResolveError::AskUser(_) => false,
    }
}

/// Resolves an alias target; a digit string is tried both as an id and as a phone number.
async fn resolve_alias_target(acc: &Account, target: &Target) -> Result<AliasTarget, ResolveError> {
    if let Target::Handle(text) = target {
        let value = strconv::strip(text);
        if strconv::is_digit_str(value) {
            let mut candidates = Vec::new();
            if let Some(id) = strconv::parse_int(value).and_then(|i| i.as_i64()) {
                candidates.push(Target::Id(id));
            }
            candidates.push(Target::Handle(value.to_owned()));
            let mut found: Vec<Entity> = Vec::new();
            for candidate in &candidates {
                match resolve_entity(acc, candidate).await {
                    Ok(e) => found.push(e),
                    Err(e) if is_skippable(&e) => {}
                    Err(e) => return Err(e),
                }
            }
            let Some(first) = found.first() else {
                return Ok(AliasTarget::NotFound);
            };
            let first_id = first.marked_id();
            if found.iter().any(|e| e.marked_id() != first_id) {
                return Ok(AliasTarget::Ambiguous);
            }
            return Ok(found.swap_remove(0).into());
        }
        if let Some(rest) = value.strip_prefix('-')
            && strconv::is_digit_str(rest)
            && let Some(id) = strconv::parse_int(value).and_then(|i| i.as_i64())
        {
            return resolve_found(acc, &Target::Id(id)).await;
        }
    }
    resolve_found(acc, target).await
}

impl From<Entity> for AliasTarget {
    fn from(e: Entity) -> Self {
        Self::Found(e)
    }
}

async fn resolve_found(acc: &Account, target: &Target) -> Result<AliasTarget, ResolveError> {
    match resolve_entity(acc, target).await {
        Ok(e) => Ok(AliasTarget::Found(e)),
        Err(ResolveError::NotFound(_)) => Ok(AliasTarget::NotFound),
        Err(e) => Err(e),
    }
}

fn not_saved(reason: &str, detail: &str) -> String {
    object_result(json!({"saved": false, "reason": reason, "detail": detail}))
}

const ALIAS_STORE_UNREADABLE: &str = "The saved-contacts file could not be read; nothing was \
     written, so the existing memories are not destroyed. Ask the user to check the aliases \
     file and retry.";

async fn set_contact_alias(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "set_contact_alias";
    let app = ctx.state();
    let alias: String = args.get("alias")?;
    let chat_id: String = args.get("chat_id")?;
    let replace: bool = args.get("replace")?;
    let account = account_arg(&args);
    let (alias, chat_id, account_ref) = (&alias, &chat_id, &account);
    with_account(app, account.clone(), false, |acc| async move {
        let key = alias_key(alias);
        if key.is_empty() {
            return Ok("Alias must not be empty.".to_owned());
        }
        if is_handle_like(&key) {
            let detail = format!(
                "'{alias}' looks like a username, phone, numeric ID or self-reference and would \
                 shadow the real one. Use a distinct nickname, e.g. add a second word."
            );
            return Ok(not_saved("alias_shadows_real_identifier", &detail));
        }
        let aliases = app.load_aliases();
        let target = if is_handle_like(chat_id) {
            Target::Handle(chat_id.clone())
        } else if let Some(id) = apply_alias(chat_id, &aliases) {
            Target::Alias {
                id,
                wording: chat_id.clone(),
            }
        } else {
            let candidates: Vec<Value> =
                tg_core::aliases::match_aliases(chat_id, &aliases, app.fuzzy)
                    .into_iter()
                    .take(5)
                    .map(|(a, r)| json!({"alias": a, "id": r.id(), "name": r.name_value()}))
                    .collect();
            let detail = format!(
                "'{chat_id}' is not an exact identifier. Save the contact by @username, phone \
                 number, numeric ID, or an alias already saved for them — never by a name you \
                 have not confirmed with the user."
            );
            return Ok(object_result(json!({
                "saved": false,
                "reason": "ambiguous_target",
                "detail": detail,
                "candidates": candidates,
            })));
        };
        let entity = match resolve_alias_target(&acc, &target).await {
            Ok(AliasTarget::Found(e)) => e,
            Ok(AliasTarget::Ambiguous) => {
                return Ok(not_saved(
                    "ambiguous_target",
                    "The number matches different contacts as an ID and phone. Use a username \
                     or a phone number with +.",
                ));
            }
            Ok(AliasTarget::NotFound) => {
                let detail = format!(
                    "Could not find '{chat_id}' on Telegram, so nothing was saved. Ask the user \
                     for the contact's @username or phone number — a bare numeric ID only \
                     works for chats this account has already seen."
                );
                return Ok(not_saved("target_not_found", &detail));
            }
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        let core = core_entity(&entity);
        let marked_id = core.marked_id();
        let ident = Some(target.ident());
        if app.policy.has_chat_policy()
            && !app
                .policy
                .is_allowed(ident, Some(&core), PolicyAction::Write)
            && let Some(text) = app
                .policy
                .check_access(ident, Some(&core), PolicyAction::Write)
        {
            return Ok(text);
        }
        let formatted = format_entity(&core);
        let blocked = app
            .policy
            .is_blocked(Some(ChatIdent::Int(marked_id)), Some(&core));
        let stored = app.aliases.update(|aliases| {
            if let Some(existing) = aliases.get(&key)
                && existing.id() != marked_id
                && !replace
            {
                let shown = match existing.fields().get("name") {
                    Some(v) if truthy(v) => plain_str(v),
                    _ => existing
                        .fields()
                        .get("id")
                        .map_or_else(|| "None".to_owned(), plain_str),
                };
                let detail = format!(
                    "'{key}' already points at {shown}. Confirm with the user, then call again \
                     with replace=True."
                );
                return object_result(json!({
                    "saved": false,
                    "reason": "alias_already_used",
                    "detail": detail,
                    "current": Value::Object(existing.fields().clone()),
                }));
            }
            let name = formatted.get("name").and_then(Value::as_str);
            let label = account_ref
                .as_deref()
                .filter(|a| !a.is_empty())
                .unwrap_or("default");
            aliases.insert(key.clone(), AliasRecord::new(marked_id, name, Some(label)));
            if blocked {
                object_result(json!({"saved": true, "alias": key}))
            } else {
                object_result(json!({
                    "saved": true,
                    "alias": key,
                    "resolved": Value::Object(formatted.clone()),
                }))
            }
        });
        Ok(match stored {
            Ok(text) => text,
            Err(AliasStoreError::Unreadable) => {
                not_saved("alias_store_unreadable", ALIAS_STORE_UNREADABLE)
            }
            Err(_) => other_reply(TOOL),
        })
    })
    .await
}

/// A JSON scalar as plain text: strings as is, `None`, `True` / `False`, numbers in their
/// shortest form.
fn plain_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => strconv::float_repr(f),
            _ => n.to_string(),
        },
        other => tg_mcp::reprfmt::repr(other),
    }
}

async fn list_contact_aliases(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |_acc| async move {
        let aliases = app.load_aliases();
        if aliases.is_empty() {
            return Ok("No aliases saved.".to_owned());
        }
        let mut keys: Vec<&String> = aliases.keys().collect();
        keys.sort();
        let mut rows: Vec<(Value, Map<String, Value>)> = Vec::new();
        for key in keys {
            let Some(record) = aliases.get(key) else {
                continue;
            };
            let id = record.fields().get("id").cloned().unwrap_or(Value::Null);
            let pos = if let Some(i) = rows.iter().position(|(rid, _)| *rid == id) {
                i
            } else {
                let mut row = Map::new();
                row.insert("id".into(), id.clone());
                row.insert("name".into(), record.name_value());
                row.insert("aliases".into(), json!([]));
                rows.push((id, row));
                rows.len() - 1
            };
            if let Some(Value::Array(list)) = rows
                .get_mut(pos)
                .and_then(|(_, row)| row.get_mut("aliases"))
            {
                list.push(json!(key));
            }
        }
        let records = rows
            .into_iter()
            .map(|(_, row)| Value::Object(row))
            .collect();
        Ok(format_tool_result(records, None))
    })
    .await
}

async fn delete_contact_alias(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "delete_contact_alias";
    let app = ctx.state();
    let alias: String = args.get("alias")?;
    let alias = &alias;
    with_account(app, account_arg(&args), false, |_acc| async move {
        let key = alias_key(alias);
        let result = app.aliases.update(|aliases| {
            if aliases.shift_remove(&key).is_some() {
                format!("Alias '{alias}' deleted.")
            } else {
                format!("Alias '{alias}' not found.")
            }
        });
        Ok(result.unwrap_or_else(|_| other_reply(TOOL)))
    })
    .await
}

#[cfg(test)]
mod tests {

    #[test]
    fn id_vectors_of_either_width_are_read() {
        let mut long = vec![0x15, 0xc4, 0xb5, 0x1c, 2, 0, 0, 0];
        long.extend_from_slice(&7_000_000_000_i64.to_le_bytes());
        long.extend_from_slice(&5_i64.to_le_bytes());
        assert_eq!(super::parse_id_vector(&long), Some(vec![7_000_000_000, 5]));
        let mut int = vec![0x15, 0xc4, 0xb5, 0x1c, 2, 0, 0, 0];
        int.extend_from_slice(&(-3_i32).to_le_bytes());
        int.extend_from_slice(&9_i32.to_le_bytes());
        assert_eq!(super::parse_id_vector(&int), Some(vec![-3, 9]));
        assert_eq!(super::parse_id_vector(&int[..12]), None);
        assert_eq!(super::parse_id_vector(&[0; 8]), None);
    }

    use super::*;

    #[test]
    fn phones() {
        assert_eq!(
            normalize_phone(" +44 20 7946 0958 ").as_deref(),
            Some("442079460958")
        );
        assert_eq!(
            normalize_phone("+1 (555) 010-99.99").as_deref(),
            Some("15550109999")
        );
        assert_eq!(normalize_phone("8 999 000-11-22"), None);
        assert_eq!(normalize_phone("+0123456789"), None);
        assert_eq!(normalize_phone("+123456"), None);
        assert_eq!(normalize_phone("+1234567"), Some("1234567".into()));
        assert_eq!(normalize_phone("+1234567890123456"), None);
    }

    #[test]
    fn limits() {
        assert_eq!(
            phone_limits(None, None, None),
            Ok(PhoneLimits {
                max_per_day: 0,
                min_interval: 0.0,
                state_file: None
            })
        );
        assert_eq!(
            phone_limits(Some("x"), None, None).unwrap_err(),
            "TELEGRAM_RESOLVE_PHONE_MAX_PER_DAY must be a whole number from 0 to 10000."
        );
        assert_eq!(
            phone_limits(None, Some("nan"), None).unwrap_err(),
            "TELEGRAM_RESOLVE_PHONE_MIN_INTERVAL_SECONDS must be a number of seconds from 0 to \
             86400."
        );
        let limits = PhoneLimits {
            max_per_day: 2,
            min_interval: 1.5,
            state_file: None,
        };
        let (refusal, kept) = admit(&[], &limits, 1000.0);
        assert_eq!(refusal, None);
        assert_eq!(kept, vec![1000.0]);
        let (refusal, kept) = admit(&kept, &limits, 1000.5);
        assert_eq!(
            refusal.as_deref(),
            Some(
                "Error: resolve_phone refused locally (lookups are spaced 1.5 s apart); no \
                 request was sent to Telegram. Retry in 1 seconds, not sooner."
            )
        );
        assert_eq!(kept, vec![1000.0]);
        let (_, kept) = admit(&kept, &limits, 1010.0);
        let (refusal, _) = admit(&kept, &limits, 1020.0);
        assert_eq!(
            refusal.as_deref(),
            Some(
                "Error: resolve_phone refused locally (the limit of 2 lookups per 24 h is used \
                 up); no request was sent to Telegram. Retry in 86380 seconds, not sooner."
            )
        );
    }

    #[test]
    fn sent_ids() {
        let short =
            enums::Updates::UpdateShortSentMessage(Box::new(types::UpdateShortSentMessage {
                out: true,
                id: 7,
                pts: 1,
                pts_count: 1,
                date: 0,
                media: None,
                entities: None,
                ttl_period: None,
            }));
        assert_eq!(
            append_first_sent_message_id("Sent.", &short),
            "Sent.\nMessageIDs: [7]"
        );
        assert_eq!(
            append_first_sent_message_id("Sent.", &enums::Updates::TooLong),
            "Sent.\nMessageIDs: [null]"
        );
    }
}
