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
    let birthday = match birthday_arg(args.raw("birthday"), super::when::now_unix()) {
        Ok(b) => b,
        Err(m) => return Ok(tg_core::errors::validation_refusal(TOOL, &m)),
    };
    let channel = args.raw("personal_channel").cloned().unwrap_or(Value::Null);
    let names_given = req.first_name.is_some() || req.last_name.is_some() || req.about.is_some();
    // With nothing at all to change the name request still goes out, as before.
    let send_names = names_given || (birthday.is_none() && channel.is_null());
    let (req, birthday, channel) = (&req, &birthday, &channel);
    with_account(app, account_arg(&args), false, |acc| async move {
        let channel = match personal_channel_arg(app, &acc, TOOL, channel).await {
            Ok(c) => c,
            Err(reply) => return Ok(reply),
        };
        if send_names && let Err(e) = acc.client.invoke(req).await {
            return Ok(rpc_reply(TOOL, e));
        }
        if let Some(birthday) = birthday {
            let req = functions::account::UpdateBirthday {
                birthday: match birthday {
                    BirthdayChange::Set(b) => Some(b.clone()),
                    BirthdayChange::Remove => None,
                },
            };
            if let Err(e) = acc.client.invoke(&req).await {
                return Ok(rpc_reply(TOOL, e));
            }
        }
        if let Some(channel) = channel {
            let req = functions::account::UpdatePersonalChannel { channel };
            if let Err(e) = acc.client.invoke(&req).await {
                return Ok(rpc_reply(TOOL, e));
            }
        }
        Ok("Profile updated.".to_owned())
    })
    .await
}

/// A change of the birthday.
#[derive(Debug, Clone, PartialEq)]
enum BirthdayChange {
    Set(enums::Birthday),
    Remove,
}

/// The `birthday` argument: `None` when not given, `Remove` for an empty string. Accepts
/// `YYYY-MM-DD`, `MM-DD` and `--MM-DD`.
fn birthday_arg(value: Option<&Value>, now: i64) -> Result<Option<BirthdayChange>, String> {
    let text = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => s.trim(),
        Some(_) => return Err("Error: birthday must be a string such as '1990-05-17'.".to_owned()),
    };
    if text.is_empty() {
        return Ok(Some(BirthdayChange::Remove));
    }
    let bad = || {
        format!(
            "Error: Invalid birthday '{text}'. Use YYYY-MM-DD, or MM-DD without the year; an \
             empty string removes it."
        )
    };
    let parts: Vec<&str> = text.trim_start_matches("--").split('-').collect();
    let numbers: Vec<i32> = parts
        .iter()
        .map(|p| p.parse::<i32>().ok().filter(|_| !p.is_empty()))
        .collect::<Option<_>>()
        .ok_or_else(bad)?;
    let (year, month, day) = match numbers.as_slice() {
        [y, m, d] if parts.first().is_some_and(|p| p.len() == 4) => (Some(*y), *m, *d),
        [m, d] => (None, *m, *d),
        _ => return Err(bad()),
    };
    // Years from 1900 up to this one.
    let this_year = 1970 + i32::try_from(now / 31_556_952).unwrap_or(0);
    let leap = year.is_none_or(|y| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return Err(bad()),
    };
    if !(1..=days).contains(&day) || year.is_some_and(|y| !(1900..=this_year).contains(&y)) {
        return Err(bad());
    }
    Ok(Some(BirthdayChange::Set(enums::Birthday::Birthday(
        Box::new(types::Birthday { day, month, year }),
    ))))
}

/// The `personal_channel` argument: `None` when not given, `inputChannelEmpty` for `""` or
/// `0` (remove), else the channel, checked against the chat policy.
async fn personal_channel_arg(
    app: &App,
    acc: &Account,
    tool: &str,
    value: &Value,
) -> Result<Option<enums::InputChannel>, String> {
    match value {
        Value::Null => return Ok(None),
        Value::String(s) if s.trim().is_empty() => return Ok(Some(enums::InputChannel::Empty)),
        Value::Number(n) if n.as_i64() == Some(0) => {
            return Ok(Some(enums::InputChannel::Empty));
        }
        _ => {}
    }
    let target = validate_target(
        app,
        Some(acc),
        tool,
        "personal_channel",
        value,
        PolicyAction::Write,
    )
    .await?;
    let entity = resolve_entity(acc, &target)
        .await
        .map_err(|e| error_reply(tool, &e))?;
    match &entity {
        Entity::Chat(enums::Chat::Channel(c)) if !c.megagroup => Ok(entity
            .input_peer()
            .as_ref()
            .and_then(tg_client::entity::input_channel_of)),
        _ => Err(tg_core::errors::validation_refusal(
            tool,
            "Error: personal_channel must be a channel (not a group or user).",
        )),
    }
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
                        "Error: Invalid photo_id {}: expected the numeric id from list_photos.",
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
                None => return Ok(format!("Error: No profile photo with id {id}.")),
            },
        };
        let photo = match find_own_profile_photo(&acc, wanted_id).await {
            Ok(p) => p,
            Err(e) => return Ok(rpc_reply(TOOL, e)),
        };
        let Some(photo) = photo else {
            return Ok(match wanted_id {
                None => "Error: No profile photo to delete.".to_owned(),
                Some(id) => format!("Error: No profile photo with id {id}."),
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
    let wanted = args
        .raw("key")
        .and_then(Value::as_str)
        .filter(|k| !k.trim().is_empty())
        .unwrap_or("last_seen")
        .to_owned();
    let keys: Vec<(&'static str, enums::InputPrivacyKey)> =
        if strconv::lower(wanted.trim()) == "all" {
            PRIVACY_KEY_NAMES
                .iter()
                .filter_map(|name| privacy_key(name))
                .collect()
        } else {
            match privacy_key(&wanted) {
                Some(k) => vec![k],
                None => return Ok(unknown_privacy_key(&wanted)),
            }
        };
    let all = keys.len() > 1;
    let keys = &keys;
    with_account(app, account_arg(&args), true, |acc| async move {
        let mut records = Vec::with_capacity(keys.len());
        for (name, key) in keys {
            let req = functions::account::GetPrivacy { key: key.clone() };
            match acc.client.invoke(&req).await {
                Ok(enums::account::PrivacyRules::PrivacyRules(rules)) => {
                    records.push(privacy_record(name, &rules));
                }
                Ok(_) => return Ok(other_reply(TOOL)),
                Err(e) => return Ok(rpc_reply(TOOL, e)),
            }
        }
        let out = if all {
            Value::Array(records)
        } else {
            records.pop().unwrap_or(Value::Null)
        };
        Ok(jsonfmt::dumps_indent2(&out).unwrap_or_default())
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
    // Close friends is the main choice when nothing wider is allowed.
    let close_friends_only = rules.rules.contains(&P::PrivacyValueAllowCloseFriends)
        && !rules
            .rules
            .iter()
            .any(|r| matches!(r, P::PrivacyValueAllowAll | P::PrivacyValueAllowContacts));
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
            P::PrivacyValueAllowCloseFriends if close_friends_only => {}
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
    if close_friends_only {
        base = "close_friends";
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
pub(crate) fn status_record(status: Option<&enums::UserStatus>) -> Value {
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

/// The privacy settings by name, in the order `key='all'` lists them.
const PRIVACY_KEY_NAMES: [&str; 14] = [
    "last_seen",
    "phone_number",
    "added_by_phone",
    "profile_photo",
    "forwards",
    "phone_call",
    "phone_p2p",
    "chat_invite",
    "voice_messages",
    "about",
    "birthday",
    "gifts_auto_save",
    "no_paid_messages",
    "saved_music",
];

/// The name and privacy key of a setting; older names (`status`, `phone`) still work.
fn privacy_key(key: &str) -> Option<(&'static str, enums::InputPrivacyKey)> {
    use enums::InputPrivacyKey as K;
    let key = strconv::lower(key.trim()).replace(['-', ' '], "_");
    Some(match key.as_str() {
        "last_seen" | "status" | "status_timestamp" | "online" => ("last_seen", K::StatusTimestamp),
        "phone_number" | "phone" => ("phone_number", K::PhoneNumber),
        "added_by_phone" | "find_by_phone" => ("added_by_phone", K::AddedByPhone),
        "profile_photo" | "photo" => ("profile_photo", K::ProfilePhoto),
        "forwards" | "forwarded_messages" => ("forwards", K::Forwards),
        "phone_call" | "calls" => ("phone_call", K::PhoneCall),
        "phone_p2p" | "p2p" => ("phone_p2p", K::PhoneP2P),
        "chat_invite" | "invites" => ("chat_invite", K::ChatInvite),
        "voice_messages" | "voice" => ("voice_messages", K::VoiceMessages),
        "about" | "bio" => ("about", K::About),
        "birthday" => ("birthday", K::Birthday),
        "gifts_auto_save" | "gifts" => ("gifts_auto_save", K::StarGiftsAutoSave),
        "no_paid_messages" => ("no_paid_messages", K::NoPaidMessages),
        "saved_music" | "music" => ("saved_music", K::SavedMusic),
        _ => return None,
    })
}

/// The refusal for a setting name that is not known.
fn unknown_privacy_key(key: &str) -> String {
    format!(
        "Error: Unsupported privacy key '{key}'. Supported keys: {}",
        PRIVACY_KEY_NAMES.join(", ")
    )
}

/// The rule for the main choice of a setting (`everybody`, `contacts`, `close_friends`,
/// `nobody`).
fn main_privacy_rule(rule: &str) -> Option<enums::InputPrivacyRule> {
    use enums::InputPrivacyRule as I;
    let rule = strconv::lower(rule.trim()).replace(['-', ' '], "_");
    Some(match rule.as_str() {
        "everybody" | "everyone" | "all" => I::InputPrivacyValueAllowAll,
        "contacts" | "my_contacts" => I::InputPrivacyValueAllowContacts,
        "close_friends" => I::InputPrivacyValueAllowCloseFriends,
        "nobody" | "none" => I::InputPrivacyValueDisallowAll,
        _ => return None,
    })
}

/// Whether a rule is a main choice rather than an exception.
fn is_main_rule(rule: &enums::PrivacyRule) -> bool {
    use enums::PrivacyRule as P;
    matches!(
        rule,
        P::PrivacyValueAllowAll
            | P::PrivacyValueAllowContacts
            | P::PrivacyValueAllowCloseFriends
            | P::PrivacyValueDisallowContacts
            | P::PrivacyValueDisallowAll
    )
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
    main: Option<enums::InputPrivacyRule>,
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
            // A new main choice replaces the old one; exceptions stay.
            other if main.is_some() && is_main_rule(other) => continue,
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
    // Telegram reads the rules in order: the main choice goes last.
    rules.extend(main);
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
    let rule: Option<String> = args.get("rule")?;
    let rule = &rule;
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
        let Some((_, privacy_key)) = privacy_key(key) else {
            return Ok(unknown_privacy_key(key));
        };
        let main = match rule.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
            None => None,
            Some(r) => match main_privacy_rule(r) {
                Some(m) => Some(m),
                None => {
                    return Ok(format!(
                        "Error: Unknown rule '{r}'. Use everybody, contacts, close_friends or \
                         nobody."
                    ));
                }
            },
        };
        let allow_users = allow_users.unwrap_or_default();
        let disallow_users = disallow_users.unwrap_or_default();
        if allow_users.is_empty() && disallow_users.is_empty() && main.is_none() {
            return Ok(
                "Error: Pass rule (everybody, contacts, close_friends or nobody), allow_users \
                 and/or disallow_users."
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
        let rules = match merged_privacy_rules(&current, allow, disallow, main) {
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
        assert!(merged_privacy_rules(&current, vec![], vec![], None).is_err());
        let current = types::account::PrivacyRules {
            rules: vec![enums::PrivacyRule::PrivacyValueAllowContacts],
            chats: vec![],
            users: vec![],
        };
        let rules = merged_privacy_rules(
            &current,
            vec![(1, user(1)), (2, user(2))],
            vec![(1, user(1))],
            None,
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

    #[test]
    fn birthdays() {
        let now = 1_700_000_000;
        let day = |d: i32, m: i32, y: Option<i32>| {
            Ok(Some(BirthdayChange::Set(enums::Birthday::Birthday(
                Box::new(types::Birthday {
                    day: d,
                    month: m,
                    year: y,
                }),
            ))))
        };
        assert_eq!(birthday_arg(None, now), Ok(None));
        assert_eq!(birthday_arg(Some(&json!(null)), now), Ok(None));
        assert_eq!(
            birthday_arg(Some(&json!("")), now),
            Ok(Some(BirthdayChange::Remove))
        );
        assert_eq!(
            birthday_arg(Some(&json!("1990-05-17")), now),
            day(17, 5, Some(1990))
        );
        assert_eq!(birthday_arg(Some(&json!("05-17")), now), day(17, 5, None));
        assert_eq!(birthday_arg(Some(&json!("--02-29")), now), day(29, 2, None));
        assert_eq!(
            birthday_arg(Some(&json!("2000-02-29")), now),
            day(29, 2, Some(2000))
        );
        for bad in [
            "1999-02-29",
            "1990-13-01",
            "1990-04-31",
            "17.05.1990",
            "2990-01-01",
            "x",
        ] {
            assert!(birthday_arg(Some(&json!(bad)), now).is_err(), "{bad}");
        }
        assert!(birthday_arg(Some(&json!(19_900_517)), now).is_err());
    }

    #[tokio::test]
    async fn blocked_personal_channel_is_refused() {
        let app = std::sync::Arc::new(App::from_env(
            crate::runtime::Accounts::default(),
            |k| match k {
                "TELEGRAM_BLOCKED_CHAT_IDS" => Some("@spam".to_owned()),
                "TELEGRAM_ALIASES_FILE" => Some("/nonexistent/aliases.json".to_owned()),
                _ => None,
            },
        ));
        let mut reg = ToolRegistry::<App>::new();
        register(&mut reg).unwrap();
        let wrapped = crate::app::with_call_scope(&reg);
        let handler = wrapped.get("update_profile").unwrap();
        let ctx = ToolContext::new(std::sync::Arc::clone(&app), "update_profile");
        let mut map = serde_json::Map::new();
        map.insert("personal_channel".into(), json!("@spam"));
        let out = handler.call(ctx, Args::from_validated(map)).await.unwrap();
        assert!(
            matches!(&out, tg_mcp::ToolOutput::Error(t) if t.contains("TELEGRAM_BLOCKED_CHAT_IDS")),
            "{out:?}"
        );
    }

    #[test]
    fn privacy_key_names() {
        use enums::InputPrivacyKey as K;
        assert_eq!(
            privacy_key("status"),
            Some(("last_seen", K::StatusTimestamp))
        );
        assert_eq!(privacy_key("phone"), Some(("phone_number", K::PhoneNumber)));
        assert_eq!(
            privacy_key("profile_photo"),
            Some(("profile_photo", K::ProfilePhoto))
        );
        assert_eq!(
            privacy_key("Voice Messages"),
            Some(("voice_messages", K::VoiceMessages))
        );
        assert_eq!(privacy_key("bio"), Some(("about", K::About)));
        assert_eq!(privacy_key("phone-p2p"), Some(("phone_p2p", K::PhoneP2P)));
        assert_eq!(privacy_key("nope"), None);
        for name in PRIVACY_KEY_NAMES {
            assert_eq!(privacy_key(name).map(|(n, _)| n), Some(name));
        }
        assert!(unknown_privacy_key("x").contains("saved_music"));
    }

    #[test]
    fn privacy_main_rule() {
        use enums::{InputPrivacyRule as I, PrivacyRule as P};
        assert_eq!(
            main_privacy_rule("Everybody"),
            Some(I::InputPrivacyValueAllowAll)
        );
        assert_eq!(
            main_privacy_rule("contacts"),
            Some(I::InputPrivacyValueAllowContacts)
        );
        assert_eq!(
            main_privacy_rule("close friends"),
            Some(I::InputPrivacyValueAllowCloseFriends)
        );
        assert_eq!(
            main_privacy_rule("nobody"),
            Some(I::InputPrivacyValueDisallowAll)
        );
        assert_eq!(main_privacy_rule("friends"), None);
        // The old main choice goes, the exceptions stay, the new choice comes last.
        let current = types::account::PrivacyRules {
            rules: vec![
                P::PrivacyValueDisallowUsers(Box::new(types::PrivacyValueDisallowUsers {
                    users: vec![3],
                })),
                P::PrivacyValueAllowChatParticipants(Box::new(
                    types::PrivacyValueAllowChatParticipants { chats: vec![8] },
                )),
                P::PrivacyValueAllowContacts,
                P::PrivacyValueDisallowAll,
            ],
            chats: vec![],
            users: vec![enums::User::User(Box::new(crate::tools::test_users::user(
                3, "Eve", None,
            )))],
        };
        let rules = merged_privacy_rules(
            &current,
            vec![],
            vec![],
            Some(I::InputPrivacyValueDisallowAll),
        )
        .ok()
        .unwrap();
        assert_eq!(rules.len(), 3);
        assert!(matches!(rules[0], I::InputPrivacyValueDisallowUsers(_)));
        assert!(matches!(
            rules[1],
            I::InputPrivacyValueAllowChatParticipants(_)
        ));
        assert_eq!(rules[2], I::InputPrivacyValueDisallowAll);
        // Without a new main choice the old one is kept.
        let kept = merged_privacy_rules(&current, vec![], vec![], None)
            .ok()
            .unwrap();
        assert_eq!(kept.len(), 4);
    }

    #[test]
    fn privacy_records() {
        use enums::PrivacyRule as P;
        let record = |rules: Vec<P>| {
            privacy_record(
                "about",
                &types::account::PrivacyRules {
                    rules,
                    chats: vec![],
                    users: vec![],
                },
            )
        };
        let r = record(vec![
            P::PrivacyValueAllowContacts,
            P::PrivacyValueDisallowAll,
        ]);
        assert_eq!(r["visible_to"], json!("contacts"));
        assert_eq!(r["setting"], json!("about"));
        let r = record(vec![P::PrivacyValueDisallowAll]);
        assert_eq!(r["visible_to"], json!("nobody"));
        let r = record(vec![
            P::PrivacyValueAllowCloseFriends,
            P::PrivacyValueDisallowAll,
        ]);
        assert_eq!(r["visible_to"], json!("close_friends"));
        assert_eq!(r["also_visible_to"], json!([]));
        let r = record(vec![
            P::PrivacyValueAllowCloseFriends,
            P::PrivacyValueAllowContacts,
        ]);
        assert_eq!(r["visible_to"], json!("contacts"));
        assert_eq!(r["also_visible_to"], json!(["close_friends"]));
    }
}
