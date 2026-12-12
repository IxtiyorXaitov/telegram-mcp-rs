//! Profile and user tools: the own profile and photo, privacy settings, full user info, bot
//! info and commands, user photos and status.

use serde_json::{Map, Value, json};
use tg_client::{Entity, ResolveError};
use tg_core::aliases::apply_alias;
use tg_core::errors::{CodePrefix, Failure, format_error};
use tg_core::format::format_entity;
use tg_core::policy::PolicyAction;
use tg_core::sanitize::{NAME_MAX_LENGTH, sanitize_name_with, sanitize_user_content};
use tg_core::{json as jsonfmt, strconv};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, validate_target,
    with_account,
};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_me", get_me)?;
    reg.register("update_profile", update_profile)?;
    reg.register("delete_profile_photo", delete_profile_photo)?;
    reg.register("set_profile_photo", set_profile_photo)?;
    reg.register("get_privacy_settings", get_privacy_settings)?;
    reg.register("set_privacy_settings", set_privacy_settings)?;
    reg.register("get_full_user", get_full_user)?;
    reg.register("get_bot_info", get_bot_info)?;
    reg.register("set_bot_commands", set_bot_commands)?;
    reg.register("get_user_photos", get_user_photos)?;
    reg.register("get_user_status", get_user_status)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared helpers

/// The error reply for a failed client request.
fn rpc_reply(tool: &str, e: tg_client::Error) -> String {
    error_reply(tool, &ResolveError::Rpc(e))
}

/// The generic error reply for a failure that is not a Telegram error (an unexpected answer
/// or an argument that cannot be sent).
fn other_reply(tool: &str) -> String {
    format_error(tool, &Failure::Other, CodePrefix::Auto, None, |_, _| {
        String::new()
    })
    .text
}

/// A user from a list (`userEmpty` has nothing to show).
fn user_of(u: &enums::User) -> Option<&types::User> {
    match u {
        enums::User::User(u) => Some(u),
        _ => None,
    }
}

/// The input user of an entity; `None` when it is not a user.
fn input_user(e: &Entity) -> Option<enums::InputUser> {
    e.input_peer()
        .as_ref()
        .and_then(tg_client::entity::input_user_of)
}

/// The input user of a user object (`inputUserSelf` for the own account).
fn input_user_of_user(u: &types::User) -> enums::InputUser {
    if u.is_self {
        enums::InputUser::InputUserSelf
    } else {
        enums::InputUser::InputUser(Box::new(types::InputUser {
            user_id: u.id,
            access_hash: u.access_hash.unwrap_or(0),
        }))
    }
}

/// The target of a tool whose chat argument is not validated: a string goes through the saved
/// aliases, a number is used as it is.
fn raw_target(app: &App, value: &Value) -> Option<Target> {
    match value {
        Value::Number(n) => n.as_i64().map(Target::Id),
        Value::String(s) => Some(match apply_alias(s, &app.load_aliases()) {
            Some(id) => Target::Alias {
                id,
                wording: s.clone(),
            },
            None => Target::Handle(s.clone()),
        }),
        _ => None,
    }
}

/// The sanitized name (`None` reads as `"[empty]"`).
fn name_of(value: Option<&str>) -> String {
    sanitize_name_with(value, NAME_MAX_LENGTH)
}

// ---------------------------------------------------------------------------------------------
// Tools

async fn get_me(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_me";
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| async move {
        Ok(match acc.client.get_me().await {
            Ok(Some(me)) => {
                let entity = core_entity(&Entity::User(me));
                jsonfmt::dumps_indent2(&Value::Object(format_entity(&entity))).unwrap_or_default()
            }
            Ok(None) => other_reply(TOOL),
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

async fn update_profile(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "update_profile";
    let app = ctx.state();
    let req = functions::account::UpdateProfile {
        first_name: args.get("first_name")?,
        last_name: args.get("last_name")?,
        about: args.get("about")?,
    };
    let req = &req;
    with_account(app, account_arg(&args), false, |acc| async move {
        Ok(match acc.client.invoke(req).await {
            Ok(_) => "Profile updated.".to_owned(),
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

/// Avatar history is read this many photos at a time when looking for one id.
const PHOTO_PAGE_SIZE: i32 = 100;

/// One page of a user's profile photos.
async fn photo_page(
    acc: &Account,
    user: enums::InputUser,
    limit: i32,
    offset: i32,
) -> Result<Vec<enums::Photo>, tg_client::Error> {
    let req = functions::photos::GetUserPhotos {
        user_id: user,
        offset,
        max_id: 0,
        limit,
    };
    Ok(match acc.client.invoke(&req).await? {
        enums::photos::Photos::Photos(p) => p.photos,
        enums::photos::Photos::Slice(p) => p.photos,
        _ => Vec::new(),
    })
}

fn photo_id(p: &enums::Photo) -> Option<i64> {
    match p {
        enums::Photo::Empty(p) => Some(p.id),
        enums::Photo::Photo(p) => Some(p.id),
        _ => None,
    }
}

/// The own profile photo with the given id, or the current one when no id is given; pages
/// through the avatar history.
async fn find_own_profile_photo(
    acc: &Account,
    wanted: Option<i64>,
) -> Result<Option<enums::Photo>, tg_client::Error> {
    let limit = if wanted.is_none() { 1 } else { PHOTO_PAGE_SIZE };
    let mut offset = 0i32;
    loop {
        let page = photo_page(acc, enums::InputUser::InputUserSelf, limit, offset).await?;
        for photo in &page {
            if wanted.is_none() || photo_id(photo) == wanted {
                return Ok(Some(photo.clone()));
            }
        }
        let len = i32::try_from(page.len()).unwrap_or(i32::MAX);
        if len < limit {
            return Ok(None);
        }
        offset = offset.saturating_add(len);
    }
}

/// The input photo of a photo (`inputPhotoEmpty` for an empty one).
fn input_photo(p: &enums::Photo) -> enums::InputPhoto {
    match p {
        enums::Photo::Photo(p) => enums::InputPhoto::InputPhoto(Box::new(types::InputPhoto {
            id: p.id,
            access_hash: p.access_hash,
            file_reference: p.file_reference.clone(),
        })),
        _ => enums::InputPhoto::Empty,
    }
}

/// The `photo_id` argument as text (`True`, `False`, `None` for booleans and null).
fn plain_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Null => "None".to_owned(),
        Value::Number(n) if n.is_f64() => n.as_f64().map_or_else(String::new, strconv::float_repr),
        other => tg_mcp::reprfmt::repr(other),
    }
}

/// Parses `photo_id` as an integer after trimming whitespace and surrounding quotes.
fn parse_photo_id(v: &Value) -> Option<strconv::WideInt> {
    let text = plain_str(v);
    let text = strconv::strip(&text).trim_matches(|c| c == '"' || c == '\'');
    strconv::parse_int(text)
}

async fn delete_profile_photo(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "delete_profile_photo";
    let app = ctx.state();
    let raw = args.raw("photo_id").cloned().unwrap_or(Value::Null);
    let raw = &raw;
    with_account(app, account_arg(&args), false, |acc| async move {
        let wanted = if raw.is_null() {
            None
        } else {
            match parse_photo_id(raw) {
                Some(id) => Some(id),
                None => {
                    return Ok(format!(
                        "Invalid photo_id {}: expected the numeric id from list_photos.",
                        tg_mcp::reprfmt::repr(raw)
                    ));
                }
            }
        };
        let wanted_id = match &wanted {
            None => None,
            Some(id) => match id.as_i64() {
                Some(id) => Some(id),
                // No photo has an id outside int64.
                None => return Ok(format!("No profile photo with id {id}.")),
            },
        };
        let photo = match find_own_profile_photo(&acc, wanted_id).await {
            Ok(p) => p,
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        let Some(photo) = photo else {
            return Ok(match wanted_id {
                None => "No profile photo to delete.".to_owned(),
                Some(id) => format!("No profile photo with id {id}."),
            });
        };
        let req = functions::photos::DeletePhotos {
            id: vec![input_photo(&photo)],
        };
        if let Err(e) = acc.client.invoke(&req).await {
            return Ok(rpc_reply(TOOL, e));
        }
        Ok(match wanted_id {
            None => "Profile photo deleted.".to_owned(),
            Some(id) => format!("Profile photo {id} deleted."),
        })
    })
    .await
}

async fn get_privacy_settings(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_privacy_settings";
    let app = ctx.state();
    with_account(app, account_arg(&args), true, |acc| async move {
        let req = functions::account::GetPrivacy {
            key: enums::InputPrivacyKey::StatusTimestamp,
        };
        Ok(match acc.client.invoke(&req).await {
            Ok(enums::account::PrivacyRules::PrivacyRules(rules)) => {
                jsonfmt::dumps_indent2(&privacy_record("last_seen", &rules)).unwrap_or_default()
            }
            Ok(_) => other_reply(TOOL),
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

/// One privacy setting as JSON: who sees it by default and the exceptions, users named.
fn privacy_record(setting: &str, rules: &types::account::PrivacyRules) -> Value {
    use enums::PrivacyRule as P;
    let person = |id: i64| -> Value {
        let user = rules.users.iter().find_map(|u| match u {
            enums::User::User(u) if u.id == id => Some(u),
            _ => None,
        });
        let mut out = Map::new();
        out.insert("id".into(), Value::from(id));
        if let Some(u) = user {
            out.insert(
                "name".into(),
                Value::from(tg_core::format::person_name(
                    u.first_name.as_deref(),
                    u.last_name.as_deref(),
                    u.deleted,
                )),
            );
            if let Some(name) = u.username.as_deref() {
                out.insert("username".into(), Value::from(name));
            }
        }
        Value::Object(out)
    };
    let mut base = "everybody";
    let (mut allow_users, mut disallow_users) = (Vec::new(), Vec::new());
    let (mut allow_chats, mut disallow_chats) = (Vec::new(), Vec::new());
    let mut also = Vec::new();
    for rule in &rules.rules {
        match rule {
            P::PrivacyValueAllowAll => base = "everybody",
            P::PrivacyValueAllowContacts => base = "contacts",
            P::PrivacyValueDisallowAll => {
                if base == "everybody" {
                    base = "nobody";
                }
            }
            P::PrivacyValueDisallowContacts => base = "nobody",
            P::PrivacyValueAllowUsers(r) => {
                allow_users.extend(r.users.iter().map(|&id| person(id)));
            }
            P::PrivacyValueDisallowUsers(r) => {
                disallow_users.extend(r.users.iter().map(|&id| person(id)));
            }
            P::PrivacyValueAllowChatParticipants(r) => allow_chats.extend(r.chats.iter().copied()),
            P::PrivacyValueDisallowChatParticipants(r) => {
                disallow_chats.extend(r.chats.iter().copied());
            }
            P::PrivacyValueAllowCloseFriends => also.push("close_friends"),
            P::PrivacyValueAllowPremium => also.push("premium_users"),
            P::PrivacyValueAllowBots => also.push("bots"),
            P::PrivacyValueDisallowBots => also.push("not_bots"),
            _ => also.push("other"),
        }
    }
    json!({
        "setting": setting,
        "visible_to": base,
        "also_visible_to": also,
        "allow_users": allow_users,
        "disallow_users": disallow_users,
        "allow_chat_members": allow_chats,
        "disallow_chat_members": disallow_chats,
    })
}

/// A user's online status as JSON.
fn status_record(status: Option<&enums::UserStatus>) -> Value {
    use enums::UserStatus as S;
    let iso = |t: i32| tg_core::time::isoformat_utc(i64::from(t));
    match status {
        Some(S::Online(s)) => json!({ "status": "online", "until": iso(s.expires) }),
        Some(S::Offline(s)) => json!({ "status": "offline", "last_seen": iso(s.was_online) }),
        Some(S::Recently(s)) => json!({ "status": "recently", "hidden_by_me": s.by_me }),
        Some(S::LastWeek(s)) => json!({ "status": "last_week", "hidden_by_me": s.by_me }),
        Some(S::LastMonth(s)) => json!({ "status": "last_month", "hidden_by_me": s.by_me }),
        Some(S::Hidden) => json!({ "status": "hidden" }),
        None | Some(_) => json!({ "status": "unknown" }),
    }
}

// ---------------------------------------------------------------------------------------------
// set_privacy_settings

/// The privacy key of a setting name (`status`, `phone`, `profile_photo`).
fn privacy_key(key: &str) -> Option<enums::InputPrivacyKey> {
    match key {
        "status" => Some(enums::InputPrivacyKey::StatusTimestamp),
        "phone" => Some(enums::InputPrivacyKey::PhoneNumber),
        "profile_photo" => Some(enums::InputPrivacyKey::ProfilePhoto),
        _ => None,
    }
}

/// A refusal whose text is safe to show.
struct PrivacyRefusal(&'static str);

/// Why the requested users could not be used.
enum PrivacyUsersError {
    /// An entry did not resolve to a user.
    Unresolved,
    /// A deliberate refusal.
    Refusal(PrivacyRefusal),
}

/// Resolves the users named for a privacy exception; refuses chats, unresolved entries and
/// the own account.
async fn resolve_privacy_users(
    acc: &Account,
    targets: &[Target],
) -> Result<Vec<(i64, enums::InputUser)>, PrivacyUsersError> {
    let mut users = Vec::with_capacity(targets.len());
    for target in targets {
        let Ok(entity) = resolve_entity(acc, target).await else {
            tracing::warn!("Could not resolve a requested privacy-rule user");
            return Err(PrivacyUsersError::Unresolved);
        };
        let Entity::User(user) = &entity else {
            return Err(PrivacyUsersError::Unresolved);
        };
        if user.is_self {
            return Err(PrivacyUsersError::Refusal(PrivacyRefusal(
                "Your own account cannot be a privacy exception.",
            )));
        }
        users.push((user.id, input_user_of_user(user)));
    }
    Ok(users)
}

/// The `Input*` twin of a rule that names no users.
fn input_privacy_rule(
    rule: &enums::PrivacyRule,
) -> Result<enums::InputPrivacyRule, PrivacyRefusal> {
    use enums::{InputPrivacyRule as I, PrivacyRule as P};
    Ok(match rule {
        P::PrivacyValueAllowContacts => I::InputPrivacyValueAllowContacts,
        P::PrivacyValueAllowAll => I::InputPrivacyValueAllowAll,
        P::PrivacyValueDisallowContacts => I::InputPrivacyValueDisallowContacts,
        P::PrivacyValueDisallowAll => I::InputPrivacyValueDisallowAll,
        P::PrivacyValueAllowChatParticipants(c) => I::InputPrivacyValueAllowChatParticipants(
            Box::new(types::InputPrivacyValueAllowChatParticipants {
                chats: c.chats.clone(),
            }),
        ),
        P::PrivacyValueDisallowChatParticipants(c) => I::InputPrivacyValueDisallowChatParticipants(
            Box::new(types::InputPrivacyValueDisallowChatParticipants {
                chats: c.chats.clone(),
            }),
        ),
        P::PrivacyValueAllowCloseFriends => I::InputPrivacyValueAllowCloseFriends,
        P::PrivacyValueAllowPremium => I::InputPrivacyValueAllowPremium,
        P::PrivacyValueAllowBots => I::InputPrivacyValueAllowBots,
        P::PrivacyValueDisallowBots => I::InputPrivacyValueDisallowBots,
        _ => {
            return Err(PrivacyRefusal(
                "Unsupported privacy rule; refusing to drop it.",
            ));
        }
    })
}

/// An insertion-ordered map from user id to input user; setting an existing id keeps its
/// position.
#[derive(Default)]
struct UserBucket(Vec<(i64, enums::InputUser)>);

impl UserBucket {
    fn set(&mut self, id: i64, user: enums::InputUser) {
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| *k == id) {
            slot.1 = user;
        } else {
            self.0.push((id, user));
        }
    }

    fn remove(&mut self, id: i64) {
        self.0.retain(|(k, _)| *k != id);
    }

    fn into_users(self) -> Vec<enums::InputUser> {
        self.0.into_iter().map(|(_, u)| u).collect()
    }
}

/// The current rules with the `allow` and `disallow` users merged into the user lists (a
/// user moves out of the opposite list); other rules are kept.
fn merged_privacy_rules(
    current: &types::account::PrivacyRules,
    allow: Vec<(i64, enums::InputUser)>,
    disallow: Vec<(i64, enums::InputUser)>,
) -> Result<Vec<enums::InputPrivacyRule>, PrivacyRefusal> {
    let known: Vec<(i64, enums::InputUser)> = current
        .users
        .iter()
        .filter_map(|u| match u {
            enums::User::User(u) => Some((u.id, input_user_of_user(u))),
            enums::User::Empty(u) => Some((u.id, enums::InputUser::Empty)),
            _ => None,
        })
        .collect();
    let lookup = |id: i64| {
        known
            .iter()
            .rev()
            .find(|(k, _)| *k == id)
            .map(|(_, u)| u.clone())
    };
    let mut allowed = UserBucket::default();
    let mut disallowed = UserBucket::default();
    let mut rest = Vec::new();
    for rule in &current.rules {
        let (ids, bucket) = match rule {
            enums::PrivacyRule::PrivacyValueAllowUsers(r) => (&r.users, &mut allowed),
            enums::PrivacyRule::PrivacyValueDisallowUsers(r) => (&r.users, &mut disallowed),
            other => {
                rest.push(input_privacy_rule(other)?);
                continue;
            }
        };
        let mut users = Vec::with_capacity(ids.len());
        for &id in ids {
            let user = lookup(id).ok_or(PrivacyRefusal(
                "Privacy rule names a user Telegram did not return.",
            ))?;
            users.push((id, user));
        }
        for (id, user) in users {
            bucket.set(id, user);
        }
    }
    // Disallow goes second so it wins when both lists name the same user.
    for (id, user) in allow {
        disallowed.remove(id);
        allowed.set(id, user);
    }
    for (id, user) in disallow {
        allowed.remove(id);
        disallowed.set(id, user);
    }
    let mut rules = Vec::new();
    if !allowed.0.is_empty() {
        rules.push(enums::InputPrivacyRule::InputPrivacyValueAllowUsers(
            Box::new(types::InputPrivacyValueAllowUsers {
                users: allowed.into_users(),
            }),
        ));
    }
    if !disallowed.0.is_empty() {
        rules.push(enums::InputPrivacyRule::InputPrivacyValueDisallowUsers(
            Box::new(types::InputPrivacyValueDisallowUsers {
                users: disallowed.into_users(),
            }),
        ));
    }
    rules.extend(rest);
    Ok(rules)
}

/// Validates a list argument item by item.
async fn validate_list(
    app: &App,
    acc: &Account,
    tool: &str,
    param: &str,
    value: Option<&Value>,
) -> Result<Option<Vec<Target>>, String> {
    let Some(Value::Array(items)) = value else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(validate_target(app, Some(acc), tool, param, item, PolicyAction::Write).await?);
    }
    Ok(Some(out))
}

async fn set_privacy_settings(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "set_privacy_settings";
    let app = ctx.state();
    let key: String = args.get("key")?;
    let key = &key;
    let args = &args;
    with_account(app, account_arg(args), false, |acc| async move {
        let allow_users =
            match validate_list(app, &acc, TOOL, "allow_users", args.raw("allow_users")).await {
                Ok(v) => v,
                Err(reply) => return Ok(reply),
            };
        let disallow_users = match validate_list(
            app,
            &acc,
            TOOL,
            "disallow_users",
            args.raw("disallow_users"),
        )
        .await
        {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let Some(privacy_key) = privacy_key(key) else {
            return Ok(format!(
                "Error: Unsupported privacy key '{key}'. Supported keys: status, phone, \
                 profile_photo"
            ));
        };
        let allow_users = allow_users.unwrap_or_default();
        let disallow_users = disallow_users.unwrap_or_default();
        if allow_users.is_empty() && disallow_users.is_empty() {
            return Ok(
                "Error: Pass allow_users and/or disallow_users. This tool only adds \
                       exceptions; the main choice is changed in the Telegram app."
                    .to_owned(),
            );
        }
        let refusal = |r: PrivacyRefusal| {
            let message = format!("Error: {} Privacy settings were not changed.", r.0);
            format_error(
                TOOL,
                &Failure::Other,
                CodePrefix::Auto,
                Some(&message),
                |_, _| String::new(),
            )
            .text
        };
        let not_found =
            "Error: Could not find a requested user; privacy settings were not changed.";
        let allow = match resolve_privacy_users(&acc, &allow_users).await {
            Ok(u) => Some(u),
            Err(PrivacyUsersError::Refusal(r)) => return Ok(refusal(r)),
            Err(PrivacyUsersError::Unresolved) => None,
        };
        let disallow = match resolve_privacy_users(&acc, &disallow_users).await {
            Ok(u) => Some(u),
            Err(PrivacyUsersError::Refusal(r)) => return Ok(refusal(r)),
            Err(PrivacyUsersError::Unresolved) => None,
        };
        let (Some(allow), Some(disallow)) = (allow, disallow) else {
            return Ok(not_found.to_owned());
        };
        let req = functions::account::GetPrivacy {
            key: privacy_key.clone(),
        };
        let current = match acc.client.invoke(&req).await {
            Ok(enums::account::PrivacyRules::PrivacyRules(r)) => r,
            Ok(_) => return Ok(other_reply(TOOL)),
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        let rules = match merged_privacy_rules(&current, allow, disallow) {
            Ok(r) => r,
            Err(r) => return Ok(refusal(r)),
        };
        let req = functions::account::SetPrivacy {
            key: privacy_key,
            rules,
        };
        Ok(match acc.client.invoke(&req).await {
            Ok(_) => format!("Privacy settings for {key} updated successfully."),
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// get_full_user

/// The user's extra usernames, without the primary one.
fn additional_usernames(user: Option<&types::User>) -> Vec<String> {
    let Some(user) = user else {
        return Vec::new();
    };
    let primary = user.username.as_deref();
    user.usernames
        .iter()
        .flatten()
        .filter_map(|u| match u {
            enums::Username::Username(u) => Some(u.username.as_str()),
            _ => None,
        })
        .filter(|u| !u.is_empty() && Some(*u) != primary)
        .map(str::to_owned)
        .collect()
}

/// The set `scam`/`fake`/`restricted`/`deleted`/`support` flags and restriction reasons.
fn trust_flags(user: Option<&types::User>) -> Map<String, Value> {
    let mut flags = Map::new();
    let Some(u) = user else {
        return flags;
    };
    for (name, set) in [
        ("scam", u.scam),
        ("fake", u.fake),
        ("restricted", u.restricted),
        ("deleted", u.deleted),
        ("support", u.support),
    ] {
        if set {
            flags.insert(name.into(), json!(true));
        }
    }
    let reasons = u.restriction_reason.as_deref().unwrap_or(&[]);
    if !reasons.is_empty() {
        let texts: Vec<Value> = reasons
            .iter()
            .map(|r| {
                let text = match r {
                    enums::RestrictionReason::RestrictionReason(r) => r.text.as_str(),
                    _ => "",
                };
                json!(sanitize_user_content(Some(text), 256, false))
            })
            .collect();
        flags.insert("restriction_reasons".into(), Value::Array(texts));
    }
    flags
}

/// The set contact, mutual contact, close friend and self flags.
fn relationship_flags(user: Option<&types::User>) -> Map<String, Value> {
    let mut flags = Map::new();
    let Some(u) = user else {
        return flags;
    };
    for (name, set) in [
        ("contact", u.contact),
        ("mutual_contact", u.mutual_contact),
        ("close_friend", u.close_friend),
        ("is_self", u.is_self),
    ] {
        if set {
            flags.insert(name.into(), json!(true));
        }
    }
    flags
}

/// The birthday as `YYYY-MM-DD`, or `--MM-DD` without a year.
fn birthday_string(full: &types::UserFull) -> Option<String> {
    let enums::Birthday::Birthday(b) = full.birthday.as_ref()? else {
        return None;
    };
    if b.day == 0 || b.month == 0 {
        return None;
    }
    Some(match b.year.filter(|&y| y != 0) {
        Some(year) => format!("{year:04}-{:02}-{:02}", b.month, b.day),
        None => format!("--{:02}-{:02}", b.month, b.day),
    })
}

/// The business location, timezone and intro, when set.
fn business_profile(full: &types::UserFull) -> Map<String, Value> {
    let mut profile = Map::new();
    if let Some(location) = &full.business_location {
        let address = match location {
            enums::BusinessLocation::BusinessLocation(l) => l.address.as_str(),
            _ => "",
        };
        profile.insert(
            "location".into(),
            json!(sanitize_user_content(Some(address), 256, false)),
        );
    }
    if let Some(hours) = &full.business_work_hours {
        let timezone = match hours {
            enums::BusinessWorkHours::BusinessWorkHours(h) => json!(h.timezone_id),
            _ => Value::Null,
        };
        profile.insert("timezone".into(), timezone);
    }
    if let Some(intro) = &full.business_intro {
        let (title, description) = match intro {
            enums::BusinessIntro::BusinessIntro(i) => (i.title.as_str(), i.description.as_str()),
            _ => ("", ""),
        };
        profile.insert(
            "intro_title".into(),
            json!(sanitize_user_content(Some(title), 256, false)),
        );
        profile.insert(
            "intro_description".into(),
            json!(sanitize_user_content(Some(description), 512, false)),
        );
    }
    profile
}

/// The public link of the personal channel, else
/// its id. The channel comes with the `users.getFullUser` answer.
fn personal_channel(full: &types::UserFull, chats: &[enums::Chat]) -> Option<String> {
    let channel_id = full.personal_channel_id.filter(|&id| id != 0)?;
    let username = chats.iter().find_map(|c| match c {
        enums::Chat::Channel(c) if c.id == channel_id => c.username.clone(),
        _ => None,
    });
    Some(match username.filter(|u| !u.is_empty()) {
        Some(u) => format!("https://t.me/{u}"),
        None => channel_id.to_string(),
    })
}

/// The id of the user's current profile photo, or `null`.
fn current_avatar_id(user: Option<&types::User>) -> Value {
    match user.and_then(|u| u.photo.as_ref()) {
        Some(enums::UserProfilePhoto::UserProfilePhoto(p)) => json!(p.photo_id),
        _ => Value::Null,
    }
}

/// The `get_full_user` record.
fn full_user_record(
    user: Option<&types::User>,
    full: &types::UserFull,
    chats: &[enums::Chat],
) -> Value {
    let opt = |f: fn(&types::User) -> Option<&String>| -> Value {
        user.and_then(f).map_or(Value::Null, |s| json!(s))
    };
    let flag = |f: fn(&types::User) -> bool| json!(user.is_some_and(f));
    let name = |v: Option<&String>| -> Value {
        if user.is_some() {
            json!(name_of(v.map(String::as_str)))
        } else {
            Value::Null
        }
    };
    let mut r = Map::new();
    r.insert("id".into(), user.map_or(Value::Null, |u| json!(u.id)));
    r.insert(
        "first_name".into(),
        name(user.and_then(|u| u.first_name.as_ref())),
    );
    r.insert(
        "last_name".into(),
        name(user.and_then(|u| u.last_name.as_ref())),
    );
    r.insert("username".into(), opt(|u| u.username.as_ref()));
    r.insert("phone".into(), opt(|u| u.phone.as_ref()));
    r.insert(
        "bio".into(),
        json!(sanitize_user_content(
            Some(full.about.as_deref().unwrap_or("")),
            1024,
            false
        )),
    );
    r.insert(
        "personal_channel".into(),
        personal_channel(full, chats).map_or(Value::Null, Value::String),
    );
    r.insert(
        "birthday".into(),
        birthday_string(full).map_or(Value::Null, Value::String),
    );
    r.insert("bot".into(), flag(|u| u.bot));
    r.insert("verified".into(), flag(|u| u.verified));
    r.insert("premium".into(), flag(|u| u.premium));
    r.insert("common_chats_count".into(), json!(full.common_chats_count));
    r.insert(
        "additional_usernames".into(),
        json!(additional_usernames(user)),
    );
    r.insert("language".into(), opt(|u| u.lang_code.as_ref()));
    r.insert("current_avatar_id".into(), current_avatar_id(user));
    r.insert("trust".into(), Value::Object(trust_flags(user)));
    r.insert(
        "relationship".into(),
        Value::Object(relationship_flags(user)),
    );
    r.insert("business".into(), Value::Object(business_profile(full)));
    r.insert(
        "private_forward_name".into(),
        json!(name_of(full.private_forward_name.as_deref())),
    );
    r.insert("pinned_message_id".into(), json!(full.pinned_msg_id));
    r.insert("gifts_count".into(), json!(full.stargifts_count));
    Value::Object(r)
}

/// Resolves a raw target and fetches `users.getFullUser` for it.
async fn fetch_full_user(
    acc: &Account,
    target: Option<&Target>,
    tool: &str,
) -> Result<(Entity, types::users::UserFull), String> {
    let Some(target) = target else {
        return Err(other_reply(tool));
    };
    let entity = resolve_entity(acc, target)
        .await
        .map_err(|e| error_reply(tool, &e))?;
    let Some(input) = input_user(&entity) else {
        return Err(other_reply(tool));
    };
    let req = functions::users::GetFullUser { id: input };
    match acc.client.invoke(&req).await {
        Ok(enums::users::UserFull::UserFull(full)) => Ok((entity, *full)),
        Ok(_) => Err(other_reply(tool)),
        Err(e) => Err(rpc_reply(tool, e)),
    }
}

async fn get_full_user(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_full_user";
    let app = ctx.state();
    let raw = args.raw("username").cloned().unwrap_or(Value::Null);
    let target = raw_target(app, &raw);
    let target = target.as_ref();
    with_account(app, account_arg(&args), true, |acc| async move {
        let (_, full) = match fetch_full_user(&acc, target, TOOL).await {
            Ok(r) => r,
            Err(reply) => return Ok(reply),
        };
        let enums::UserFull::UserFull(full_user) = &full.full_user else {
            return Ok(other_reply(TOOL));
        };
        let user = full.users.first().and_then(user_of);
        Ok(jsonfmt::dumps_value(&full_user_record(
            user,
            full_user,
            &full.chats,
        )))
    })
    .await
}

async fn get_bot_info(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_bot_info";
    let app = ctx.state();
    let raw = args.raw("bot_username").cloned().unwrap_or(Value::Null);
    let target = raw_target(app, &raw);
    let target = target.as_ref();
    with_account(app, account_arg(&args), true, |acc| async move {
        let (entity, full) = match fetch_full_user(&acc, target, TOOL).await {
            Ok(r) => r,
            Err(reply) => return Ok(reply),
        };
        let Entity::User(user) = &entity else {
            return Ok(other_reply(TOOL));
        };
        let mut info = Map::new();
        info.insert("id".into(), json!(user.id));
        info.insert("username".into(), json!(user.username));
        info.insert(
            "first_name".into(),
            json!(name_of(user.first_name.as_deref())),
        );
        info.insert(
            "last_name".into(),
            json!(name_of(user.last_name.as_deref())),
        );
        info.insert("is_bot".into(), json!(user.bot));
        info.insert("verified".into(), json!(user.verified));
        if let enums::UserFull::UserFull(f) = &full.full_user {
            info.insert(
                "about".into(),
                json!(sanitize_user_content(f.about.as_deref(), 1024, false)),
            );
        }
        let out = json!({ "bot_info": Value::Object(info) });
        Ok(jsonfmt::dumps_indent2(&out).unwrap_or_default())
    })
    .await
}

async fn set_bot_commands(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "set_bot_commands";
    let app = ctx.state();
    let bot_username: String = args.get("bot_username")?;
    let commands: Vec<Value> = args.get("commands")?;
    let target = raw_target(app, &Value::String(bot_username.clone()));
    let (bot_username, commands, target) = (&bot_username, &commands, target.as_ref());
    with_account(app, account_arg(&args), false, |acc| async move {
        let me = match acc.client.get_me().await {
            Ok(me) => me,
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        if !me.is_some_and(|m| m.bot) {
            return Ok(
                "Error: This function can only be used by bot accounts. Your current \
                       Telegram account is a regular user account, not a bot."
                    .to_owned(),
            );
        }
        let mut bot_commands = Vec::with_capacity(commands.len());
        for c in commands {
            let field = |k: &str| c.get(k).and_then(Value::as_str).map(str::to_owned);
            let (Some(command), Some(description)) = (field("command"), field("description"))
            else {
                return Ok(other_reply(TOOL));
            };
            bot_commands.push(enums::BotCommand::BotCommand(Box::new(types::BotCommand {
                command,
                description,
                ephemeral: false,
            })));
        }
        let Some(target) = target else {
            return Ok(other_reply(TOOL));
        };
        if let Err(e) = resolve_entity(&acc, target).await {
            return Ok(error_reply(TOOL, &e));
        }
        let req = functions::bots::SetBotCommands {
            scope: enums::BotCommandScope::Default,
            lang_code: "en".to_owned(),
            commands: bot_commands,
        };
        Ok(match acc.client.invoke(&req).await {
            Ok(_) => format!("Bot commands set for {bot_username}."),
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

async fn get_user_photos(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_user_photos";
    let app = ctx.state();
    let raw = args.raw("user_id").cloned().unwrap_or(Value::Null);
    let limit: i64 = args.get("limit")?;
    let raw = &raw;
    with_account(app, account_arg(&args), true, |acc| async move {
        let target = match validate_target(
            app,
            Some(&acc),
            TOOL,
            "user_id",
            raw,
            PolicyAction::Read,
        )
        .await
        {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        let entity = match resolve_entity(&acc, &target).await {
            Ok(e) => e,
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        // A limit outside int32 or a target that is not a user cannot be sent.
        let (Some(input), Ok(limit)) = (input_user(&entity), i32::try_from(limit)) else {
            return Ok(other_reply(TOOL));
        };
        Ok(match photo_page(&acc, input, limit, 0).await {
            Ok(photos) => {
                let ids: Vec<Value> = photos.iter().map(|p| json!(photo_id(p))).collect();
                jsonfmt::dumps_indent2(&Value::Array(ids)).unwrap_or_default()
            }
            Err(e) => rpc_reply(TOOL, e),
        })
    })
    .await
}

async fn get_user_status(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_user_status";
    let app = ctx.state();
    let raw = args.raw("user_id").cloned().unwrap_or(Value::Null);
    let raw = &raw;
    with_account(app, account_arg(&args), true, |acc| async move {
        let target = match validate_target(
            app,
            Some(&acc),
            TOOL,
            "user_id",
            raw,
            PolicyAction::Read,
        )
        .await
        {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        Ok(match resolve_entity(&acc, &target).await {
            Ok(Entity::User(u)) => {
                jsonfmt::dumps_indent2(&status_record(u.status.as_ref())).unwrap_or_default()
            }
            // Only users have an online status.
            Ok(_) => other_reply(TOOL),
            Err(e) => error_reply(TOOL, &e),
        })
    })
    .await
}

async fn set_profile_photo(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "set_profile_photo";
    let app = ctx.state();
    let file_path: String = args.get("file_path")?;
    let ctx = &ctx;
    let file_path = &file_path;
    with_account(app, account_arg(&args), false, |acc| async move {
        let path = match super::media::files::readable(ctx, file_path, TOOL).await {
            Ok(p) => p,
            Err(reply) => return Ok(reply),
        };
        let res: Result<(), ResolveError> = async {
            let up = super::media::transfer::upload_file(&acc.client, &path, None).await?;
            acc.client
                .invoke(&functions::photos::UploadProfilePhoto {
                    fallback: false,
                    bot: None,
                    file: Some(up.file),
                    video: None,
                    video_start_ts: None,
                    video_emoji_markup: None,
                })
                .await?;
            Ok(())
        }
        .await;
        Ok(match res {
            Ok(()) => format!("Profile photo updated from {}.", path.display()),
            Err(e) => error_reply(TOOL, &e),
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: i64) -> enums::InputUser {
        enums::InputUser::InputUser(Box::new(types::InputUser {
            user_id: id,
            access_hash: id * 10,
        }))
    }

    #[test]
    fn photo_ids() {
        assert_eq!(
            parse_photo_id(&json!(" '12' ")).and_then(|i| i.as_i64()),
            Some(12)
        );
        assert_eq!(
            parse_photo_id(&json!("\"5\"")).and_then(|i| i.as_i64()),
            Some(5)
        );
        assert_eq!(parse_photo_id(&json!(7)).and_then(|i| i.as_i64()), Some(7));
        assert!(parse_photo_id(&json!("abc")).is_none());
        assert!(parse_photo_id(&json!(1.5)).is_none());
        assert!(parse_photo_id(&json!(true)).is_none());
    }

    #[test]
    fn privacy_merge() {
        let current = types::account::PrivacyRules {
            rules: vec![
                enums::PrivacyRule::PrivacyValueAllowUsers(Box::new(
                    types::PrivacyValueAllowUsers { users: vec![1, 2] },
                )),
                enums::PrivacyRule::PrivacyValueAllowContacts,
            ],
            chats: vec![],
            users: vec![],
        };
        assert!(merged_privacy_rules(&current, vec![], vec![]).is_err());
        let current = types::account::PrivacyRules {
            rules: vec![enums::PrivacyRule::PrivacyValueAllowContacts],
            chats: vec![],
            users: vec![],
        };
        let rules = merged_privacy_rules(
            &current,
            vec![(1, user(1)), (2, user(2))],
            vec![(1, user(1))],
        )
        .ok()
        .unwrap();
        assert_eq!(
            rules,
            vec![
                enums::InputPrivacyRule::InputPrivacyValueAllowUsers(Box::new(
                    types::InputPrivacyValueAllowUsers {
                        users: vec![user(2)]
                    }
                )),
                enums::InputPrivacyRule::InputPrivacyValueDisallowUsers(Box::new(
                    types::InputPrivacyValueDisallowUsers {
                        users: vec![user(1)]
                    }
                )),
                enums::InputPrivacyRule::InputPrivacyValueAllowContacts,
            ]
        );
    }
}
