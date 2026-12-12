//! Community tools: list the joined communities and the chats inside one.

use serde_json::{Map, Value, json};
use tg_client::Entity;
use tg_core::errors::privacy_refusal;
use tg_core::json as jsonfmt;
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::sanitize_name;
use tg_core::strconv;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::chats::{Call, Fail, chat_marked_id, chat_title, fail_reply, policy_entity, run};
use crate::app::App;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("list_communities", list_communities)?;
    reg.register("get_community_chats", get_community_chats)?;
    Ok(())
}

/// Offset between a bare community id and its marked form.
const COMMUNITY_BARE_ID_OFFSET: i128 = 1_000_000_000_000;

/// `chat.id` of any chat object.
fn bare_id(c: &enums::Chat) -> i64 {
    match c {
        enums::Chat::Empty(x) => x.id,
        enums::Chat::Chat(x) => x.id,
        enums::Chat::Forbidden(x) => x.id,
        enums::Chat::Channel(x) => x.id,
        enums::Chat::ChannelForbidden(x) => x.id,
        enums::Chat::Community(x) => x.id,
        enums::Chat::CommunityForbidden(x) => x.id,
        _ => 0,
    }
}

/// Whether the account created the chat; `false` for chat kinds without the flag.
fn is_creator(c: &enums::Chat) -> bool {
    match c {
        enums::Chat::Chat(x) => x.creator,
        enums::Chat::Channel(x) => x.creator,
        enums::Chat::Community(x) => x.creator,
        _ => false,
    }
}

/// Whether the chat has a photo set.
fn has_photo(c: &enums::Chat) -> bool {
    let photo = match c {
        enums::Chat::Chat(x) => &x.photo,
        enums::Chat::Channel(x) => &x.photo,
        enums::Chat::Community(x) => &x.photo,
        _ => return false,
    };
    matches!(photo, enums::ChatPhoto::ChatPhoto(_))
}

/// Creation date as ISO 8601 UTC, `null` when missing or 0.
fn created(c: &enums::Chat) -> Value {
    let date = match c {
        enums::Chat::Chat(x) => x.date,
        enums::Chat::Channel(x) => x.date,
        enums::Chat::Community(x) => x.date,
        _ => 0,
    };
    if date == 0 {
        Value::Null
    } else {
        json!(isoformat_utc(i64::from(date)))
    }
}

/// The `list_communities` record of one community.
fn community_record(c: &enums::Chat) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("id".into(), json!(chat_marked_id(c)));
    out.insert(
        "title".into(),
        json!(sanitize_name(chat_title(c).unwrap_or(""))),
    );
    out.insert("creator".into(), json!(is_creator(c)));
    out.insert("created".into(), created(c));
    out.insert("has_photo".into(), json!(has_photo(c)));
    let collapsed = matches!(c, enums::Chat::Community(x) if x.collapsed_in_dialogs);
    out.insert("collapsed_in_dialogs".into(), json!(collapsed));
    out
}

/// The `get_community_chats` record of one chat in a community, with its role.
fn community_chat_record(c: &enums::Chat, bare: i64, role: &str) -> Map<String, Value> {
    let (broadcast, megagroup, username, usernames, linked) = match c {
        enums::Chat::Channel(x) => (
            x.broadcast,
            x.megagroup,
            x.username.clone(),
            x.usernames.as_deref().unwrap_or(&[]),
            x.linked_community_id,
        ),
        _ => (false, false, None, &[][..], None),
    };
    let kind = if broadcast && !megagroup {
        "channel"
    } else {
        "group"
    };
    let username = username.filter(|u| !u.is_empty()).or_else(|| {
        usernames.iter().find_map(|u| match u {
            enums::Username::Username(u) if u.active => Some(u.username.clone()),
            _ => None,
        })
    });
    let mut out = Map::new();
    out.insert("id".into(), json!(chat_marked_id(c)));
    out.insert("raw_id".into(), json!(bare));
    out.insert(
        "title".into(),
        json!(sanitize_name(chat_title(c).unwrap_or(""))),
    );
    out.insert("type".into(), json!(kind));
    out.insert("username".into(), username.map_or(Value::Null, Value::from));
    out.insert("creator".into(), json!(is_creator(c)));
    out.insert(
        "linked_community_id".into(),
        linked.filter(|&v| v != 0).map_or(Value::Null, Value::from),
    );
    out.insert("role_in_community".into(), json!(role));
    out.insert("has_photo".into(), json!(has_photo(c)));
    out
}

/// Whether a chat passes the access policies (always, when none is active).
fn visible(c: &Call<'_>, chat: &enums::Chat) -> bool {
    if !c.app.policy.has_chat_policy() {
        return true;
    }
    let pe = policy_entity(&Entity::Chat(chat.clone()));
    c.app.policy.is_allowed(
        Some(ChatIdent::Int(chat_marked_id(chat))),
        Some(&pe),
        PolicyAction::Read,
    )
}

/// The communities the account has joined.
async fn load_joined(c: &Call<'_>) -> Result<Vec<enums::Chat>, Fail> {
    let r = c
        .acc
        .client
        .invoke(&functions::communities::GetJoinedCommunities)
        .await?;
    Ok(match r {
        enums::messages::Chats::Chats(x) => x.chats,
        enums::messages::Chats::Slice(x) => x.chats,
        _ => Vec::new(),
    })
}

async fn list_communities(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    run(
        ctx.state(),
        &args,
        "list_communities",
        true,
        |c| async move {
            let communities = match load_joined(&c).await {
                Ok(x) => x,
                Err(e) => return fail_reply(c.tool, &e),
            };
            let mut items = Vec::new();
            let mut skipped = 0u64;
            for entity in &communities {
                if !visible(&c, entity) {
                    skipped += 1;
                    continue;
                }
                items.push(Value::Object(community_record(entity)));
            }
            let payload = json!({
                "count": items.len(),
                "privacy_skipped": skipped,
                "communities": items,
            });
            jsonfmt::dumps_indent2(&payload).unwrap_or_default()
        },
    )
    .await
}

/// The ids a numeric identifier may stand for (as given, bare, marked and `-100` forms).
/// `None` for a non-numeric identifier, `Err` when the digits do not parse as an integer.
fn community_id_probes(ident: &str) -> Result<Option<Vec<i128>>, ()> {
    let unsigned = ident.trim_start_matches('-');
    if !strconv::is_digit_str(unsigned) {
        return Ok(None);
    }
    let value = strconv::parse_int(ident).ok_or(())?.to_string();
    let Ok(value) = value.parse::<i128>() else {
        // Too large to be any id.
        return Ok(Some(Vec::new()));
    };
    let mut probes = vec![value];
    if value > 0 {
        probes.push(value - COMMUNITY_BARE_ID_OFFSET);
    } else {
        probes.push(-value);
        probes.push(-value - COMMUNITY_BARE_ID_OFFSET);
        let digits = (-value).to_string();
        if let Some(rest) = digits.strip_prefix("100")
            && !rest.is_empty()
            && let Ok(v) = rest.parse::<i128>()
        {
            probes.push(v);
        }
    }
    Ok(Some(probes))
}

/// Finds a community by id, or by a case-insensitive title substring for a non-numeric
/// identifier; also says whether it matched by id.
fn find_community<'c>(
    communities: &'c [enums::Chat],
    ident: &str,
) -> Result<Option<(&'c enums::Chat, bool)>, ()> {
    let probes = community_id_probes(ident)?;
    let needle = strconv::lower(ident);
    for entity in communities {
        match &probes {
            Some(p) => {
                let bare = i128::from(bare_id(entity));
                let marked = i128::from(chat_marked_id(entity));
                if p.contains(&bare) || p.contains(&marked) {
                    return Ok(Some((entity, true)));
                }
            }
            None => {
                if strconv::lower(chat_title(entity).unwrap_or("")).contains(&needle) {
                    return Ok(Some((entity, false)));
                }
            }
        }
    }
    Ok(None)
}

/// The identifier argument as trimmed text (`True`/`False`/`None` for those JSON values).
fn identifier_text(v: &Value) -> String {
    match v {
        Value::String(s) => strconv::strip(s).to_owned(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

async fn get_community_chats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let ident = identifier_text(args.raw("community").unwrap_or(&Value::Null));
    let ident = ident.as_str();
    run(
        ctx.state(),
        &args,
        "get_community_chats",
        true,
        |c| async move {
            match community_chats_body(&c, ident).await {
                Ok(text) => text,
                Err(e) => fail_reply(c.tool, &e),
            }
        },
    )
    .await
}

async fn community_chats_body(c: &Call<'_>, ident: &str) -> Result<String, Fail> {
    let communities = load_joined(c).await?;
    let Some((target, by_id)) = find_community(&communities, ident).map_err(|()| Fail::Generic)?
    else {
        return Ok(format!(
            "Error: No joined community matches '{}'. list_communities shows the ones you are in.",
            tg_core::sanitize::sanitize_name(ident)
        ));
    };
    let marked = chat_marked_id(target);
    let pe = policy_entity(&Entity::Chat(target.clone()));
    let access =
        c.app
            .policy
            .check_access(Some(ChatIdent::Int(marked)), Some(&pe), PolicyAction::Read);
    if let Some(err) = access {
        if by_id {
            return Ok(privacy_refusal(c.tool, Some(&err)));
        }
        let policy = if err.contains("TELEGRAM_BLOCKED_CHAT_IDS") {
            "TELEGRAM_BLOCKED_CHAT_IDS"
        } else {
            "TELEGRAM_ALLOWED_CHAT_IDS"
        };
        let msg =
            format!("Access to the selected community is restricted by privacy policy ({policy}).");
        return Ok(privacy_refusal(c.tool, Some(&msg)));
    }
    if c.acc.client.get_me().await?.is_none() {
        return Err(Fail::Generic);
    }
    let access_hash = match target {
        enums::Chat::Community(x) => x.access_hash,
        enums::Chat::CommunityForbidden(x) => x.access_hash,
        enums::Chat::Channel(x) => x.access_hash,
        enums::Chat::ChannelForbidden(x) => Some(x.access_hash),
        _ => Some(0),
    }
    .ok_or(Fail::Generic)?;
    let community_bare = bare_id(target);
    let r = c
        .acc
        .client
        .invoke(&functions::communities::GetParticipantJoinedChats {
            community: enums::InputChannel::InputChannel(Box::new(types::InputChannel {
                channel_id: community_bare,
                access_hash,
            })),
            participant: enums::InputPeer::InputPeerSelf,
        })
        .await?;
    let enums::communities::ParticipantJoinedChats::ParticipantJoinedChats(r) = r else {
        return Err(Fail::Generic);
    };
    let mut chats = Vec::new();
    let mut skipped = 0u64;
    for chat in &r.chats {
        let bare = bare_id(chat);
        if bare == community_bare {
            continue;
        }
        let role = if r.creator_chat_ids.contains(&bare) {
            "creator"
        } else if r.joined_chat_ids.contains(&bare) {
            "member"
        } else {
            "unknown"
        };
        let record = community_chat_record(chat, bare, role);
        if !visible(c, chat) {
            skipped += 1;
            continue;
        }
        chats.push(Value::Object(record));
    }
    let mut payload = community_record(target);
    payload.insert("chats".into(), Value::Array(chats));
    payload.insert("privacy_skipped".into(), json!(skipped));
    Ok(jsonfmt::dumps_indent2(&Value::Object(payload)).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn probes() {
        assert_eq!(community_id_probes("abc"), Ok(None));
        assert_eq!(community_id_probes("-"), Ok(None));
        assert_eq!(community_id_probes("--5"), Err(()));
        let p = community_id_probes("1095183913239").unwrap().unwrap();
        assert_eq!(p, vec![1_095_183_913_239, 95_183_913_239]);
        let p = community_id_probes("-1001095183913239").unwrap().unwrap();
        assert!(p.contains(&1_095_183_913_239));
        let p = community_id_probes("-2095183913239").unwrap().unwrap();
        assert!(p.contains(&1_095_183_913_239));
    }
}
