//! Join requests and invite link management: list, approve or decline join requests; list,
//! edit, revoke and delete invite links.

use serde_json::{Map, Value, json};
use tg_client::entity::input_user_of;
use tg_client::{Entity, PeerRef};
use tg_core::format::person_name;
use tg_core::json as jsonfmt;
use tg_core::sanitize::{sanitize_name, sanitize_user_content};
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::chat_settings::visible;
use super::groups::{Fail, InviteOptions, check_arg, raw, reply, resolve};
use super::when::now_unix;
use crate::app::{App, Target, account_arg, with_account};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("list_join_requests", list_join_requests)?;
    reg.register("handle_join_requests", handle_join_requests)?;
    reg.register("list_invite_links", list_invite_links)?;
    reg.register("edit_invite_link", edit_invite_link)?;
    reg.register("delete_invite_link", delete_invite_link)?;
    Ok(())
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

/// Validates one chat or user argument, or returns its refusal as the tool's reply.
macro_rules! arg {
    ($app:expr, $acc:expr, $tool:expr, $args:expr, $param:expr, $readonly:expr) => {
        match check_arg($app, $acc, $tool, $param, &raw($args, $param), $readonly).await {
            Ok(t) => t,
            Err(text) => return Ok(text),
        }
    };
}

/// Resolves a validated argument, or returns the error reply.
macro_rules! entity {
    ($app:expr, $acc:expr, $tool:expr, $target:expr) => {
        match resolve($app, $acc, $target).await {
            Ok(e) => e,
            Err(f) => return Ok(reply($tool, &f)),
        }
    };
}

/// Returns the validation refusal for a bad argument.
macro_rules! checked {
    ($tool:expr, $value:expr) => {
        match $value {
            Ok(v) => v,
            Err(m) => return Ok(tg_core::errors::validation_refusal($tool, &m)),
        }
    };
}

fn input_peer(e: &Entity) -> Result<enums::InputPeer, Fail> {
    e.input_peer().ok_or(Fail::Other)
}

fn input_user(e: &Entity) -> Result<enums::InputUser, Fail> {
    e.input_peer()
        .as_ref()
        .and_then(input_user_of)
        .ok_or(Fail::Other)
}

fn dumps(v: &Value) -> String {
    jsonfmt::dumps_indent2(v).unwrap_or_default()
}

/// The `limit` argument, 1 to 100.
fn page_limit(args: &Args) -> Result<i32, String> {
    match raw(args, "limit").as_i64() {
        Some(n) if (1..=100).contains(&n) => i32::try_from(n).map_err(|_| String::new()),
        _ => Err("Error: limit must be between 1 and 100.".to_owned()),
    }
}

/// A non-empty string argument.
fn text_arg(args: &Args, name: &str) -> Option<String> {
    match raw(args, name) {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => None,
    }
}

/// An invite link as Telegram expects it: `t.me/+abc`, `+abc` and `abc` become
/// `https://t.me/+abc`.
fn invite_link(text: &str) -> String {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return text.to_owned();
    }
    if lower.starts_with("t.me/") || lower.starts_with("telegram.me/") {
        return format!("https://{text}");
    }
    format!("https://t.me/+{}", text.trim_start_matches('+'))
}

/// A user as JSON: id, sanitized name and username.
fn user_record(u: &types::User) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("user_id".into(), Value::from(u.id));
    let name = person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted);
    m.insert("name".into(), Value::from(sanitize_name(&name)));
    if let Some(username) = u.username.as_deref().filter(|s| !s.is_empty()) {
        m.insert("username".into(), Value::from(sanitize_name(username)));
    }
    m
}

fn find_user(users: &[enums::User], id: i64) -> Option<&types::User> {
    users.iter().find_map(|u| match u {
        enums::User::User(u) if u.id == id => Some(&**u),
        _ => None,
    })
}

/// The admin named by `admin_id`, or the own account when it is null.
async fn admin_arg(
    app: &App,
    acc: &Account,
    tool: &str,
    args: &Args,
    readonly: bool,
) -> Result<enums::InputUser, String> {
    if args.is_null("admin_id") {
        return Ok(enums::InputUser::InputUserSelf);
    }
    let target = check_arg(app, acc, tool, "admin_id", &raw(args, "admin_id"), readonly).await?;
    let entity = resolve(app, acc, &target)
        .await
        .map_err(|f| reply(tool, &f))?;
    input_user(&entity)
        .map_err(|_| tg_core::errors::validation_refusal(tool, "Error: admin_id must be a user."))
}

// ---------------------------------------------------------------------------------------------
// list_join_requests
// ---------------------------------------------------------------------------------------------

/// A `date:user_id` paging cursor.
fn parse_cursor(text: &str) -> Option<(i32, i64)> {
    let (date, user) = text.trim().split_once(':')?;
    Some((date.parse().ok()?, user.parse().ok()?))
}

/// The `messages.getChatInviteImporters` request for pending join requests.
fn join_requests_request(
    peer: enums::InputPeer,
    link: Option<String>,
    query: Option<String>,
    limit: i32,
    offset: Option<(i32, enums::InputUser)>,
) -> functions::messages::GetChatInviteImporters {
    let (offset_date, offset_user) = offset.unwrap_or((0, enums::InputUser::Empty));
    functions::messages::GetChatInviteImporters {
        requested: true,
        subscription_expired: false,
        peer,
        link,
        q: query,
        offset_date,
        offset_user,
        limit,
    }
}

/// The pending join requests as JSON, without users the chat policy hides.
fn join_requests_reply(
    app: &App,
    chat: &Target,
    res: &types::messages::ChatInviteImporters,
    limit: i32,
) -> String {
    let mut requests = Vec::new();
    for importer in &res.importers {
        let enums::ChatInviteImporter::ChatInviteImporter(i) = importer else {
            continue;
        };
        let user = find_user(&res.users, i.user_id);
        if user.is_some_and(|u| !visible(app, &Entity::User(Box::new(u.clone())))) {
            continue;
        }
        let mut m = user.map_or_else(
            || {
                let mut m = Map::new();
                m.insert("user_id".into(), Value::from(i.user_id));
                m
            },
            user_record,
        );
        m.insert(
            "requested_at".into(),
            Value::from(isoformat_utc(i.date.into())),
        );
        if let Some(about) = i.about.as_deref().filter(|a| !a.is_empty()) {
            m.insert(
                "about".into(),
                Value::from(sanitize_user_content(Some(about), 256, false)),
            );
        }
        if i.via_chatlist {
            m.insert("via_shared_folder".into(), Value::Bool(true));
        }
        requests.push(Value::Object(m));
    }
    let next = res
        .importers
        .last()
        .filter(|_| i32::try_from(res.importers.len()).unwrap_or(i32::MAX) >= limit)
        .and_then(|last| match last {
            enums::ChatInviteImporter::ChatInviteImporter(i) => {
                Some(format!("{}:{}", i.date, i.user_id))
            }
            _ => None,
        });
    let mut out = Map::new();
    out.insert("chat_id".into(), Value::from(chat.to_string()));
    out.insert("total".into(), Value::from(res.count));
    out.insert("requests".into(), Value::Array(requests));
    if let Some(next) = next {
        out.insert("next_offset".into(), Value::from(next));
    }
    dumps(&Value::Object(out))
}

tool!(list_join_requests, list_join_requests_on, true);

async fn list_join_requests_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "list_join_requests";
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let limit = checked!(T, page_limit(args));
    let cursor = match text_arg(args, "offset") {
        None => None,
        Some(c) => Some(checked!(
            T,
            parse_cursor(&c).ok_or_else(|| {
                "Error: offset must be the next_offset of a previous result.".to_owned()
            })
        )),
    };
    let entity = entity!(app, acc, T, &chat);
    let offset = match cursor {
        None => None,
        Some((date, user_id)) => {
            let user = acc
                .client
                .get_input_entity(PeerRef::Id(user_id))
                .await
                .ok()
                .as_ref()
                .and_then(input_user_of)
                .unwrap_or(enums::InputUser::Empty);
            Some((date, user))
        }
    };
    let link = text_arg(args, "link").map(|l| invite_link(&l));
    let res: Result<String, Fail> = async {
        let req = join_requests_request(
            input_peer(&entity)?,
            link,
            text_arg(args, "query"),
            limit,
            offset,
        );
        match acc.client.invoke(&req).await? {
            enums::messages::ChatInviteImporters::ChatInviteImporters(r) => {
                Ok(join_requests_reply(app, &chat, &r, limit))
            }
            _ => Err(Fail::Other),
        }
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

// ---------------------------------------------------------------------------------------------
// handle_join_requests
// ---------------------------------------------------------------------------------------------

/// Whether `action` approves (`approve`) or declines (`decline`).
fn approves(action: &str) -> Result<bool, String> {
    match action.trim().to_ascii_lowercase().as_str() {
        "approve" | "accept" | "allow" => Ok(true),
        "decline" | "reject" | "deny" | "dismiss" => Ok(false),
        other => Err(format!(
            "Error: Unknown action '{other}'. Use 'approve' or 'decline'."
        )),
    }
}

/// Which requests are handled: one user's, or all (optionally only those from one link).
#[derive(Debug, PartialEq, Eq)]
enum Requesters {
    One,
    All { link: Option<String> },
}

fn requesters(has_user: bool, all: bool, link: Option<String>) -> Result<Requesters, String> {
    match (has_user, all) {
        (true, true) => Err("Error: pass either user_id or all=True, not both.".to_owned()),
        (false, false) => {
            Err("Error: pass user_id, or all=True for every pending request.".to_owned())
        }
        (true, false) if link.is_some() => {
            Err("Error: link only applies with all=True.".to_owned())
        }
        (true, false) => Ok(Requesters::One),
        (false, true) => Ok(Requesters::All { link }),
    }
}

tool!(handle_join_requests, handle_join_requests_on, false);

async fn handle_join_requests_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "handle_join_requests";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let action: String = args.get("action")?;
    let approved = checked!(T, approves(&action));
    let all: bool = args.get("all")?;
    let link = text_arg(args, "link").map(|l| invite_link(&l));
    let which = checked!(T, requesters(!args.is_null("user_id"), all, link));
    let user = match which {
        Requesters::One => Some(arg!(app, acc, T, args, "user_id", false)),
        Requesters::All { .. } => None,
    };
    let entity = entity!(app, acc, T, &chat);
    let verb = if approved { "Approved" } else { "Declined" };
    let res: Result<String, Fail> = async {
        let peer = input_peer(&entity)?;
        let updates = match (&which, &user) {
            (Requesters::One, Some(u)) => {
                let member = resolve(app, acc, u).await?;
                acc.client
                    .invoke(&functions::messages::HideChatJoinRequest {
                        approved,
                        peer,
                        user_id: input_user(&member)?,
                    })
                    .await?
            }
            (Requesters::All { link }, _) => {
                acc.client
                    .invoke(&functions::messages::HideAllChatJoinRequests {
                        approved,
                        peer,
                        link: link.clone(),
                    })
                    .await?
            }
            (Requesters::One, None) => return Err(Fail::Other),
        };
        acc.client.feed_own_updates(&updates);
        Ok(match (&which, &user) {
            (Requesters::All { link: Some(l) }, _) => {
                format!("{verb} all pending join requests made with {l} in chat {chat}.")
            }
            (Requesters::All { link: None }, _) => {
                format!("{verb} all pending join requests in chat {chat}.")
            }
            (_, Some(u)) => format!("{verb} the join request of user {u} in chat {chat}."),
            (_, None) => format!("{verb} the join request in chat {chat}."),
        })
    }
    .await;
    Ok(match res {
        Ok(text) => text,
        Err(f) if f.is("HideRequesterMissingError") => tg_core::errors::validation_refusal(
            T,
            &format!(
                "Error: user {} has no pending join request in chat {chat}.",
                user.as_ref().map_or_else(String::new, ToString::to_string)
            ),
        ),
        Err(f) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// list_invite_links, edit_invite_link, delete_invite_link
// ---------------------------------------------------------------------------------------------

/// An invite link as JSON.
fn invite_record(invite: &enums::ExportedChatInvite, now: i64) -> Value {
    let enums::ExportedChatInvite::ChatInviteExported(i) = invite else {
        return json!({"link": null, "public_join_requests": true});
    };
    let mut m = Map::new();
    m.insert("link".into(), Value::from(i.link.as_str()));
    if let Some(title) = i.title.as_deref().filter(|t| !t.is_empty()) {
        m.insert("title".into(), Value::from(sanitize_name(title)));
    }
    m.insert("admin_id".into(), Value::from(i.admin_id));
    m.insert("created".into(), Value::from(isoformat_utc(i.date.into())));
    m.insert(
        "expires".into(),
        i.expire_date
            .map_or(Value::Null, |t| Value::from(isoformat_utc(t.into()))),
    );
    if i.expire_date.is_some_and(|t| i64::from(t) <= now) {
        m.insert("expired".into(), Value::Bool(true));
    }
    m.insert("usage".into(), Value::from(i.usage.unwrap_or(0)));
    m.insert(
        "usage_limit".into(),
        i.usage_limit.map_or(Value::Null, Value::from),
    );
    m.insert("request_needed".into(), Value::Bool(i.request_needed));
    if let Some(n) = i.requested {
        m.insert("pending_requests".into(), Value::from(n));
    }
    m.insert("permanent".into(), Value::Bool(i.permanent));
    m.insert("revoked".into(), Value::Bool(i.revoked));
    Value::Object(m)
}

/// A `date:link` paging cursor.
fn parse_link_cursor(text: &str) -> Option<(i32, String)> {
    let (date, link) = text.trim().split_once(':')?;
    Some((date.parse().ok()?, link.to_owned()))
}

/// The `messages.getExportedChatInvites` request.
fn invite_links_request(
    peer: enums::InputPeer,
    admin_id: enums::InputUser,
    revoked: bool,
    limit: i32,
    offset: Option<(i32, String)>,
) -> functions::messages::GetExportedChatInvites {
    let (offset_date, offset_link) = offset.map_or((None, None), |(d, l)| (Some(d), Some(l)));
    functions::messages::GetExportedChatInvites {
        revoked,
        peer,
        admin_id,
        offset_date,
        offset_link,
        limit,
    }
}

fn invite_links_reply(
    chat: &Target,
    res: &types::messages::ExportedChatInvites,
    limit: i32,
    now: i64,
) -> String {
    let links: Vec<Value> = res.invites.iter().map(|i| invite_record(i, now)).collect();
    let next = res
        .invites
        .last()
        .filter(|_| i32::try_from(res.invites.len()).unwrap_or(i32::MAX) >= limit)
        .and_then(|last| match last {
            enums::ExportedChatInvite::ChatInviteExported(i) => {
                Some(format!("{}:{}", i.date, i.link))
            }
            _ => None,
        });
    let mut out = Map::new();
    out.insert("chat_id".into(), Value::from(chat.to_string()));
    out.insert("total".into(), Value::from(res.count));
    out.insert("links".into(), Value::Array(links));
    if let Some(next) = next {
        out.insert("next_offset".into(), Value::from(next));
    }
    dumps(&Value::Object(out))
}

tool!(list_invite_links, list_invite_links_on, true);

async fn list_invite_links_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "list_invite_links";
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let limit = checked!(T, page_limit(args));
    let revoked: bool = args.get("revoked")?;
    let offset = match text_arg(args, "offset") {
        None => None,
        Some(c) => Some(checked!(
            T,
            parse_link_cursor(&c).ok_or_else(|| {
                "Error: offset must be the next_offset of a previous result.".to_owned()
            })
        )),
    };
    let admin = match admin_arg(app, acc, T, args, true).await {
        Ok(a) => a,
        Err(text) => return Ok(text),
    };
    let entity = entity!(app, acc, T, &chat);
    let res: Result<String, Fail> = async {
        let req = invite_links_request(input_peer(&entity)?, admin, revoked, limit, offset);
        match acc.client.invoke(&req).await? {
            enums::messages::ExportedChatInvites::ExportedChatInvites(r) => {
                Ok(invite_links_reply(&chat, &r, limit, now_unix()))
            }
            _ => Err(Fail::Other),
        }
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

/// The `messages.editExportedChatInvite` request.
fn edit_request(
    peer: enums::InputPeer,
    link: String,
    options: &InviteOptions,
    revoke: bool,
) -> functions::messages::EditExportedChatInvite {
    functions::messages::EditExportedChatInvite {
        revoked: revoke,
        peer,
        link,
        expire_date: options.expire_date,
        usage_limit: options.usage_limit,
        request_needed: options.request_needed,
        title: options.title.clone(),
    }
}

/// The edited link (and the new primary link when the primary one was revoked) as JSON.
fn edited_reply(res: &enums::messages::ExportedChatInvite, now: i64) -> String {
    let mut out = Map::new();
    match res {
        enums::messages::ExportedChatInvite::ExportedChatInvite(r) => {
            out.insert("invite".into(), invite_record(&r.invite, now));
        }
        enums::messages::ExportedChatInvite::Replaced(r) => {
            out.insert("invite".into(), invite_record(&r.invite, now));
            out.insert("new_invite".into(), invite_record(&r.new_invite, now));
        }
        _ => {}
    }
    dumps(&Value::Object(out))
}

tool!(edit_invite_link, edit_invite_link_on, false);

async fn edit_invite_link_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "edit_invite_link";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let link: String = args.get("link")?;
    let revoke: bool = args.get("revoke")?;
    let now = now_unix();
    let options = checked!(T, InviteOptions::from_args(args, now, true));
    if !revoke && !options.is_set() {
        return Ok(tg_core::errors::validation_refusal(
            T,
            "Error: nothing to change. Pass revoke=True or a new expire_date, usage_limit, \
             request_needed or title.",
        ));
    }
    let entity = entity!(app, acc, T, &chat);
    let res: Result<String, Fail> = async {
        let req = edit_request(input_peer(&entity)?, invite_link(&link), &options, revoke);
        Ok(edited_reply(&acc.client.invoke(&req).await?, now))
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

/// What `delete_invite_link` deletes.
#[derive(Debug, PartialEq, Eq)]
enum Deletion {
    Link(String),
    AllRevoked,
}

fn deletion(link: Option<String>, all_revoked: bool) -> Result<Deletion, String> {
    match (link, all_revoked) {
        (Some(_), true) => Err("Error: pass either link or all_revoked=True, not both.".to_owned()),
        (None, false) => Err("Error: pass link, or all_revoked=True.".to_owned()),
        (Some(l), false) => Ok(Deletion::Link(invite_link(&l))),
        (None, true) => Ok(Deletion::AllRevoked),
    }
}

tool!(delete_invite_link, delete_invite_link_on, false);

async fn delete_invite_link_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "delete_invite_link";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let all_revoked: bool = args.get("all_revoked")?;
    let what = checked!(T, deletion(text_arg(args, "link"), all_revoked));
    if matches!(what, Deletion::Link(_)) && !args.is_null("admin_id") {
        return Ok(tg_core::errors::validation_refusal(
            T,
            "Error: admin_id only applies with all_revoked=True.",
        ));
    }
    let admin = match admin_arg(app, acc, T, args, false).await {
        Ok(a) => a,
        Err(text) => return Ok(text),
    };
    let entity = entity!(app, acc, T, &chat);
    let res: Result<String, Fail> = async {
        let peer = input_peer(&entity)?;
        Ok(match &what {
            Deletion::Link(link) => {
                acc.client
                    .invoke(&functions::messages::DeleteExportedChatInvite {
                        peer,
                        link: link.clone(),
                    })
                    .await?;
                format!("Invite link {link} deleted from chat {chat}.")
            }
            Deletion::AllRevoked => {
                let own = matches!(admin, enums::InputUser::InputUserSelf);
                acc.client
                    .invoke(&functions::messages::DeleteRevokedExportedChatInvites {
                        peer,
                        admin_id: admin.clone(),
                    })
                    .await?;
                if own {
                    format!("Deleted your revoked invite links in chat {chat}.")
                } else {
                    format!("Deleted the admin's revoked invite links in chat {chat}.")
                }
            }
        })
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Accounts;
    use crate::tools::test_users::user;

    fn args(v: Value) -> Args {
        match v {
            Value::Object(map) => Args::from_validated(map),
            _ => Args::default(),
        }
    }

    fn app(blocked: &str) -> App {
        let blocked = blocked.to_owned();
        App::from_env(Accounts::default(), move |k| match k {
            "TELEGRAM_BLOCKED_CHAT_IDS" => Some(blocked.clone()),
            "TELEGRAM_ALIASES_FILE" => Some("/nonexistent/aliases.json".to_owned()),
            _ => None,
        })
    }

    fn peer() -> enums::InputPeer {
        enums::InputPeer::Chat(Box::new(types::InputPeerChat { chat_id: 9 }))
    }

    #[test]
    fn invite_links_are_normalized() {
        assert_eq!(invite_link("https://t.me/+AbC"), "https://t.me/+AbC");
        assert_eq!(invite_link("t.me/+AbC"), "https://t.me/+AbC");
        assert_eq!(invite_link("+AbC"), "https://t.me/+AbC");
        assert_eq!(invite_link(" AbC "), "https://t.me/+AbC");
        assert_eq!(
            invite_link("telegram.me/joinchat/AbC"),
            "https://telegram.me/joinchat/AbC"
        );
    }

    #[test]
    fn join_request_listing() {
        let req = join_requests_request(peer(), None, Some("ann".into()), 50, None);
        assert!(req.requested);
        assert_eq!(req.q.as_deref(), Some("ann"));
        assert_eq!(req.offset_date, 0);
        assert_eq!(req.offset_user, enums::InputUser::Empty);
        let paged = join_requests_request(
            peer(),
            Some("https://t.me/+x".into()),
            None,
            2,
            Some((100, enums::InputUser::InputUserSelf)),
        );
        assert_eq!(paged.offset_date, 100);
        assert_eq!(paged.link.as_deref(), Some("https://t.me/+x"));
        assert_eq!(parse_cursor("1700000000:42"), Some((1_700_000_000, 42)));
        assert_eq!(parse_cursor("x:42"), None);

        let importer = |user_id: i64, date: i32| {
            enums::ChatInviteImporter::ChatInviteImporter(Box::new(types::ChatInviteImporter {
                requested: true,
                via_chatlist: user_id == 2,
                user_id,
                date,
                about: (user_id == 1).then(|| "Hi, let me in".to_owned()),
                approved_by: None,
            }))
        };
        let res = types::messages::ChatInviteImporters {
            count: 5,
            importers: vec![importer(1, 10), importer(2, 20), importer(3, 30)],
            users: vec![
                enums::User::User(Box::new(user(1, "Ann", Some("ann")))),
                enums::User::User(Box::new(user(2, "Bob", None))),
                enums::User::User(Box::new(user(3, "Blocked", None))),
            ],
        };
        let out: Value =
            serde_json::from_str(&join_requests_reply(&app("3"), &Target::Id(-9), &res, 3))
                .unwrap();
        assert_eq!(out["total"], json!(5));
        assert_eq!(out["requests"].as_array().unwrap().len(), 2);
        assert_eq!(out["requests"][0]["username"], json!("ann"));
        assert_eq!(out["requests"][0]["about"], json!("Hi, let me in"));
        assert_eq!(out["requests"][1]["via_shared_folder"], json!(true));
        assert_eq!(out["next_offset"], json!("30:3"));
        let short: Value =
            serde_json::from_str(&join_requests_reply(&app(""), &Target::Id(-9), &res, 50))
                .unwrap();
        assert_eq!(short.get("next_offset"), None);
    }

    #[test]
    fn join_request_decisions() {
        assert_eq!(approves("Approve"), Ok(true));
        assert_eq!(approves("decline"), Ok(false));
        assert!(approves("maybe").is_err());
        assert_eq!(requesters(true, false, None), Ok(Requesters::One));
        assert_eq!(
            requesters(false, true, Some("l".into())),
            Ok(Requesters::All {
                link: Some("l".into())
            })
        );
        assert!(requesters(true, true, None).is_err());
        assert!(requesters(false, false, None).is_err());
        assert!(requesters(true, false, Some("l".into())).is_err());
    }

    fn invite(link: &str, date: i32, expire: Option<i32>) -> enums::ExportedChatInvite {
        enums::ExportedChatInvite::ChatInviteExported(Box::new(types::ChatInviteExported {
            revoked: false,
            permanent: false,
            request_needed: true,
            link: link.to_owned(),
            admin_id: 77,
            date,
            start_date: None,
            expire_date: expire,
            usage_limit: None,
            usage: Some(4),
            requested: Some(2),
            subscription_expired: None,
            title: Some("Team".into()),
            subscription_pricing: None,
        }))
    }

    #[test]
    fn invite_link_listing() {
        let req = invite_links_request(peer(), enums::InputUser::InputUserSelf, true, 10, None);
        assert!(req.revoked);
        assert_eq!(req.offset_date, None);
        assert_eq!(req.offset_link, None);
        let cursor = parse_link_cursor("50:https://t.me/+b").unwrap();
        assert_eq!(cursor, (50, "https://t.me/+b".to_owned()));
        let paged = invite_links_request(
            peer(),
            enums::InputUser::InputUserSelf,
            false,
            10,
            Some(cursor),
        );
        assert_eq!(paged.offset_date, Some(50));
        assert_eq!(paged.offset_link.as_deref(), Some("https://t.me/+b"));

        let res = types::messages::ExportedChatInvites {
            count: 3,
            invites: vec![
                invite("https://t.me/+a", 40, Some(60)),
                invite("https://t.me/+b", 50, None),
            ],
            users: Vec::new(),
        };
        let out: Value =
            serde_json::from_str(&invite_links_reply(&Target::Id(-9), &res, 2, 100)).unwrap();
        assert_eq!(out["total"], json!(3));
        let first = &out["links"][0];
        assert_eq!(first["title"], json!("Team"));
        assert_eq!(first["usage"], json!(4));
        assert_eq!(first["pending_requests"], json!(2));
        assert_eq!(first["expired"], json!(true));
        assert_eq!(first["expires"], json!("1970-01-01T00:01:00+00:00"));
        assert_eq!(out["links"][1].get("expired"), None);
        assert_eq!(out["next_offset"], json!("50:https://t.me/+b"));
    }

    #[test]
    fn invite_link_edits() {
        let options = InviteOptions::from_args(
            &args(json!({"usage_limit": 0, "request_needed": false, "title": "New"})),
            100,
            true,
        )
        .unwrap();
        let req = edit_request(peer(), "https://t.me/+a".into(), &options, false);
        assert!(!req.revoked);
        assert_eq!(req.usage_limit, Some(0));
        assert_eq!(req.request_needed, Some(false));
        assert_eq!(req.title.as_deref(), Some("New"));
        assert_eq!(req.expire_date, None);
        let revoke = edit_request(peer(), "l".into(), &InviteOptions::default(), true);
        assert!(revoke.revoked);
        assert_eq!(revoke.request_needed, None);

        let replaced = enums::messages::ExportedChatInvite::Replaced(Box::new(
            types::messages::ExportedChatInviteReplaced {
                invite: invite("https://t.me/+old", 1, None),
                new_invite: invite("https://t.me/+new", 2, None),
                users: Vec::new(),
            },
        ));
        let out: Value = serde_json::from_str(&edited_reply(&replaced, 100)).unwrap();
        assert_eq!(out["new_invite"]["link"], json!("https://t.me/+new"));
        assert_eq!(
            deletion(Some("+a".into()), false),
            Ok(Deletion::Link("https://t.me/+a".into()))
        );
        assert_eq!(deletion(None, true), Ok(Deletion::AllRevoked));
        assert!(deletion(None, false).is_err());
        assert!(deletion(Some("a".into()), true).is_err());
    }

    #[tokio::test]
    async fn blocked_chats_are_refused() {
        let app = std::sync::Arc::new(app("-5, @spam"));
        let mut reg = ToolRegistry::<App>::new();
        register(&mut reg).unwrap();
        let wrapped = crate::app::with_call_scope(&reg);
        for (tool, call) in [
            ("list_join_requests", json!({"chat_id": -5})),
            (
                "handle_join_requests",
                json!({"chat_id": 6, "action": "approve", "user_id": "@spam"}),
            ),
            ("list_invite_links", json!({"chat_id": 6, "admin_id": -5})),
            ("edit_invite_link", json!({"chat_id": "@spam", "link": "x"})),
            ("delete_invite_link", json!({"chat_id": -5, "link": "x"})),
        ] {
            let handler = wrapped.get(tool).unwrap();
            let ctx = ToolContext::new(std::sync::Arc::clone(&app), tool);
            let out = handler.call(ctx, args(call)).await.unwrap();
            assert!(
                matches!(&out, tg_mcp::ToolOutput::Error(t) if t.contains("TELEGRAM_BLOCKED_CHAT_IDS")),
                "{tool}: {out:?}"
            );
        }
    }
}
