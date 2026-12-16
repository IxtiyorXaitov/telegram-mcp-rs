//! Account tools: logged-in sessions and usernames.

use serde_json::{Map, Value};
use tg_client::Entity;
use tg_client::entity::input_channel_of;
use tg_core::json as jsonfmt;
use tg_core::sanitize::sanitize_name;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::groups::{Fail, check_arg, raw, reply, resolve};
use crate::app::{App, account_arg, with_account};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("list_sessions", list_sessions)?;
    reg.register("terminate_session", terminate_session)?;
    reg.register("set_username", set_username)?;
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

fn refusal(tool: &str, message: &str) -> String {
    tg_core::errors::validation_refusal(tool, message)
}

/// Text another device reported about itself.
fn device_text(s: &str) -> Value {
    if s.trim().is_empty() {
        Value::Null
    } else {
        Value::from(sanitize_name(s))
    }
}

// ---------------------------------------------------------------------------------------------
// list_sessions, terminate_session
// ---------------------------------------------------------------------------------------------

/// One session as JSON. The hash is a string: it does not fit a JSON number exactly.
fn session_record(a: &types::Authorization) -> Value {
    let mut m = Map::new();
    m.insert("hash".into(), Value::from(a.hash.to_string()));
    m.insert("current".into(), Value::Bool(a.current));
    m.insert("device".into(), device_text(&a.device_model));
    m.insert("platform".into(), device_text(&a.platform));
    m.insert("system_version".into(), device_text(&a.system_version));
    let app = format!("{} {}", a.app_name.trim(), a.app_version.trim());
    m.insert("app".into(), device_text(&app));
    m.insert("official_app".into(), Value::Bool(a.official_app));
    m.insert("api_id".into(), Value::from(a.api_id));
    m.insert(
        "created".into(),
        Value::from(isoformat_utc(a.date_created.into())),
    );
    m.insert(
        "last_active".into(),
        Value::from(isoformat_utc(a.date_active.into())),
    );
    m.insert("ip".into(), device_text(&a.ip));
    let place: Vec<&str> = [a.region.trim(), a.country.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    m.insert("location".into(), device_text(&place.join(", ")));
    if a.password_pending {
        m.insert("password_pending".into(), Value::Bool(true));
    }
    if a.unconfirmed {
        m.insert("unconfirmed".into(), Value::Bool(true));
    }
    Value::Object(m)
}

fn authorizations(res: &enums::account::Authorizations) -> (i32, Vec<&types::Authorization>) {
    match res {
        enums::account::Authorizations::Authorizations(r) => (
            r.authorization_ttl_days,
            r.authorizations
                .iter()
                .filter_map(|a| match a {
                    enums::Authorization::Authorization(a) => Some(&**a),
                    _ => None,
                })
                .collect(),
        ),
        _ => (0, Vec::new()),
    }
}

/// The sessions as JSON, the current one first, then by last activity.
fn sessions_reply(res: &enums::account::Authorizations) -> String {
    let (ttl, mut list) = authorizations(res);
    list.sort_by_key(|a| (!a.current, std::cmp::Reverse(a.date_active)));
    let mut out = Map::new();
    out.insert("count".into(), Value::from(list.len()));
    out.insert("inactive_sessions_end_after_days".into(), Value::from(ttl));
    out.insert(
        "sessions".into(),
        Value::Array(list.into_iter().map(session_record).collect()),
    );
    jsonfmt::dumps_indent2(&Value::Object(out)).unwrap_or_default()
}

tool!(list_sessions, list_sessions_on, true);

async fn list_sessions_on(_app: &App, acc: &Account, _args: &Args) -> Result<String, ToolError> {
    const T: &str = "list_sessions";
    Ok(
        match acc
            .client
            .invoke(&functions::account::GetAuthorizations)
            .await
        {
            Ok(res) => sessions_reply(&res),
            Err(e) => reply(T, &Fail::from(e)),
        },
    )
}

/// The `hash` argument: a number or the string `list_sessions` shows.
fn hash_arg(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Why a session may not be terminated, or the session that may.
fn session_to_end<'a>(
    hash: i64,
    sessions: &[&'a types::Authorization],
) -> Result<&'a types::Authorization, String> {
    let found = sessions.iter().find(|a| a.hash == hash);
    match found {
        Some(a) if a.current => Err(current_session_refusal()),
        Some(a) => Ok(a),
        None if hash == 0 => Err(current_session_refusal()),
        None => Err(format!(
            "Error: No session with hash {hash}. Use list_sessions to see the sessions."
        )),
    }
}

fn current_session_refusal() -> String {
    "Error: That is the session this server uses; terminating it would log this server out. \
     End it from another device, or remove the account from this server instead."
        .to_owned()
}

tool!(terminate_session, terminate_session_on, false);

async fn terminate_session_on(_app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "terminate_session";
    let Some(hash) = hash_arg(&raw(args, "hash")) else {
        return Ok(refusal(
            T,
            "Error: hash must be the session hash from list_sessions.",
        ));
    };
    if hash == 0 {
        return Ok(refusal(T, &current_session_refusal()));
    }
    let res = match acc
        .client
        .invoke(&functions::account::GetAuthorizations)
        .await
    {
        Ok(r) => r,
        Err(e) => return Ok(reply(T, &Fail::from(e))),
    };
    let (_, sessions) = authorizations(&res);
    let session = match session_to_end(hash, &sessions) {
        Ok(s) => s,
        Err(m) => return Ok(refusal(T, &m)),
    };
    let what = format!(
        "{} on {}",
        sanitize_name(&format!("{} {}", session.app_name, session.app_version)),
        sanitize_name(&session.device_model)
    );
    Ok(
        match acc
            .client
            .invoke(&functions::account::ResetAuthorization { hash })
            .await
        {
            Ok(_) => format!("Session {hash} ({what}) terminated."),
            Err(e) => {
                let f = Fail::from(e);
                if f.is("FreshResetAuthorisationForbiddenError") {
                    refusal(
                        T,
                        "Error: Telegram does not let a session that is less than a day old \
                         end other sessions. Try again later.",
                    )
                } else {
                    reply(T, &f)
                }
            }
        },
    )
}

// ---------------------------------------------------------------------------------------------
// set_username
// ---------------------------------------------------------------------------------------------

/// The username without `@` or a `t.me/` prefix; `Err` for characters Telegram never
/// accepts.
fn username_arg(text: &str) -> Result<String, String> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    let stripped = ["https://t.me/", "http://t.me/", "t.me/", "@"]
        .iter()
        .find_map(|p| lower.starts_with(p).then(|| text.get(p.len()..)))
        .flatten()
        .unwrap_or(text);
    if stripped
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        Ok(stripped.to_owned())
    } else {
        Err(format!(
            "Error: '{}' is not a valid username: use letters, digits and underscores.",
            sanitize_name(text)
        ))
    }
}

/// The reply for a username request that Telegram refused for a reason it names.
fn username_refusal(f: &Fail, username: &str) -> Option<String> {
    Some(if f.is("UsernameOccupiedError") {
        format!("Error: @{username} is already taken.")
    } else if f.is("UsernameInvalidError") {
        format!(
            "Error: @{username} is not a valid username (5-32 characters: letters, digits and \
             underscores, starting with a letter)."
        )
    } else if f.is("UsernamePurchaseAvailableError") {
        format!("Error: @{username} is taken, but its owner offers it for sale on Fragment.")
    } else {
        return None;
    })
}

/// Whose username changes.
enum Owner {
    Me,
    Channel(enums::InputChannel),
}

tool!(set_username, set_username_on, false);

async fn set_username_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "set_username";
    let raw_name: String = args.get("username")?;
    let check_only: bool = args.get("check_only")?;
    let username = match username_arg(&raw_name) {
        Ok(u) => u,
        Err(m) => return Ok(refusal(T, &m)),
    };
    if username.is_empty() && check_only {
        return Ok(refusal(T, "Error: pass the username to check."));
    }
    let (owner, chat) = if args.is_null("chat_id") {
        (Owner::Me, None)
    } else {
        let chat = match check_arg(app, acc, T, "chat_id", &raw(args, "chat_id"), false).await {
            Ok(t) => t,
            Err(text) => return Ok(text),
        };
        let entity = match resolve(app, acc, &chat).await {
            Ok(e) => e,
            Err(f) => return Ok(reply(T, &f)),
        };
        let channel = match &entity {
            Entity::Chat(enums::Chat::Channel(_)) => {
                entity.input_peer().as_ref().and_then(input_channel_of)
            }
            _ => None,
        };
        let Some(channel) = channel else {
            return Ok(refusal(
                T,
                "Error: only channels and supergroups have usernames (upgrade a basic group \
                 with upgrade_group_to_supergroup first).",
            ));
        };
        (Owner::Channel(channel), Some(chat))
    };
    if check_only {
        let res = match &owner {
            Owner::Me => {
                acc.client
                    .invoke(&functions::account::CheckUsername {
                        username: username.clone(),
                    })
                    .await
            }
            Owner::Channel(channel) => {
                acc.client
                    .invoke(&functions::channels::CheckUsername {
                        channel: channel.clone(),
                        username: username.clone(),
                    })
                    .await
            }
        };
        return Ok(match res.map_err(Fail::from) {
            Ok(true) => format!("@{username} is available."),
            Ok(false) => format!("@{username} is taken."),
            Err(f) => username_refusal(&f, &username).unwrap_or_else(|| reply(T, &f)),
        });
    }
    let res = match &owner {
        Owner::Me => acc
            .client
            .invoke(&functions::account::UpdateUsername {
                username: username.clone(),
            })
            .await
            .map(|_| ()),
        Owner::Channel(channel) => acc
            .client
            .invoke(&functions::channels::UpdateUsername {
                channel: channel.clone(),
                username: username.clone(),
            })
            .await
            .map(|_| ()),
    };
    let whose = chat.map_or_else(
        || "Your username".to_owned(),
        |c| format!("Username of chat {c}"),
    );
    Ok(match res.map_err(Fail::from) {
        Ok(()) if username.is_empty() => format!("{whose} removed."),
        Ok(()) => format!("{whose} set to @{username}."),
        Err(f) if f.is("UsernameNotModifiedError") => {
            format!("{whose} is already @{username}; nothing changed.")
        }
        Err(f) => username_refusal(&f, &username).unwrap_or_else(|| reply(T, &f)),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::runtime::Accounts;

    fn session(hash: i64, current: bool, active: i32) -> types::Authorization {
        types::Authorization {
            current,
            official_app: true,
            password_pending: false,
            encrypted_requests_disabled: false,
            call_requests_disabled: false,
            unconfirmed: hash == 3,
            sim_bind_primary: false,
            hash,
            device_model: "MacBook Pro".into(),
            platform: "macOS".into(),
            system_version: "15.1".into(),
            api_id: 2040,
            app_name: "Telegram Desktop".into(),
            app_version: "5.9".into(),
            date_created: 1_700_000_000,
            date_active: active,
            ip: "203.0.113.5".into(),
            country: "Uzbekistan".into(),
            region: "Tashkent".into(),
        }
    }

    #[test]
    fn session_listing() {
        let res = enums::account::Authorizations::Authorizations(Box::new(
            types::account::Authorizations {
                authorization_ttl_days: 180,
                authorizations: vec![
                    enums::Authorization::Authorization(Box::new(session(3, false, 1_700_000_100))),
                    enums::Authorization::Authorization(Box::new(session(
                        -9_100_000_000_000_000_001,
                        false,
                        1_700_000_500,
                    ))),
                    enums::Authorization::Authorization(Box::new(session(0, true, 1_700_000_000))),
                ],
            },
        ));
        let out: Value = serde_json::from_str(&sessions_reply(&res)).unwrap();
        assert_eq!(out["count"], json!(3));
        assert_eq!(out["inactive_sessions_end_after_days"], json!(180));
        let sessions = out["sessions"].as_array().unwrap();
        assert_eq!(sessions[0]["current"], json!(true));
        assert_eq!(sessions[1]["hash"], json!("-9100000000000000001"));
        assert_eq!(sessions[2]["unconfirmed"], json!(true));
        assert_eq!(sessions[0]["app"], json!("Telegram Desktop 5.9"));
        assert_eq!(sessions[0]["location"], json!("Tashkent, Uzbekistan"));
        assert_eq!(sessions[0]["ip"], json!("203.0.113.5"));
        assert_eq!(
            sessions[0]["last_active"],
            json!("2023-11-14T22:13:20+00:00")
        );

        let (_, list) = authorizations(&res);
        assert!(
            session_to_end(0, &list)
                .unwrap_err()
                .contains("this server uses")
        );
        assert_eq!(session_to_end(3, &list).unwrap().hash, 3);
        assert!(
            session_to_end(4, &list)
                .unwrap_err()
                .contains("No session with hash 4")
        );
        let current = session(77, true, 0);
        assert!(
            session_to_end(77, &[&current])
                .unwrap_err()
                .contains("this server uses")
        );
        assert_eq!(
            hash_arg(&json!("-9100000000000000001")),
            Some(-9_100_000_000_000_000_001)
        );
        assert_eq!(hash_arg(&json!(12)), Some(12));
        assert_eq!(hash_arg(&json!("abc")), None);
    }

    #[test]
    fn usernames() {
        assert_eq!(username_arg("@New_Name"), Ok("New_Name".to_owned()));
        assert_eq!(
            username_arg("https://t.me/someone"),
            Ok("someone".to_owned())
        );
        assert_eq!(username_arg(""), Ok(String::new()));
        assert!(username_arg("bad name").is_err());
        assert!(username_arg("emoji\u{1f600}").is_err());
    }

    #[tokio::test]
    async fn blocked_chats_are_refused() {
        let app = std::sync::Arc::new(App::from_env(Accounts::default(), |k| match k {
            "TELEGRAM_BLOCKED_CHAT_IDS" => Some("-5".to_owned()),
            "TELEGRAM_ALIASES_FILE" => Some("/nonexistent/aliases.json".to_owned()),
            _ => None,
        }));
        let mut reg = ToolRegistry::<App>::new();
        register(&mut reg).unwrap();
        let wrapped = crate::app::with_call_scope(&reg);
        let call = |tool: &'static str, v: Value| {
            let handler = wrapped.get(tool).unwrap();
            let ctx = ToolContext::new(std::sync::Arc::clone(&app), tool);
            let map = match v {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            async move { handler.call(ctx, Args::from_validated(map)).await.unwrap() }
        };
        let out = call(
            "set_username",
            json!({"username": "x", "chat_id": -5, "check_only": false}),
        )
        .await;
        assert!(
            matches!(&out, tg_mcp::ToolOutput::Error(t) if t.contains("TELEGRAM_BLOCKED_CHAT_IDS")),
            "{out:?}"
        );
    }
}
