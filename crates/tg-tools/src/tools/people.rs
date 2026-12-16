//! People you know: contacts' birthdays and online status, and the chats you use most.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use tg_client::Entity;
use tg_core::format::person_name;
use tg_core::json as jsonfmt;
use tg_core::sanitize::sanitize_name;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::chat_settings::visible;
use super::groups::{Fail, entity_title, raw, reply};
use super::profile::status_record;
use super::when::{DAY, now_unix};
use crate::app::{App, account_arg, entity_type, with_account};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_contact_birthdays", get_contact_birthdays)?;
    reg.register("get_top_peers", get_top_peers)?;
    reg.register("get_contacts_online", get_contacts_online)?;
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

fn dumps(v: &Value) -> String {
    jsonfmt::dumps_indent2(v).unwrap_or_default()
}

fn users_by_id(users: &[enums::User]) -> HashMap<i64, &types::User> {
    users
        .iter()
        .filter_map(|u| match u {
            enums::User::User(u) => Some((u.id, &**u)),
            _ => None,
        })
        .collect()
}

/// A user's id, sanitized name and username.
fn user_fields(u: &types::User) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("user_id".into(), Value::from(u.id));
    let name = person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted);
    m.insert("name".into(), Value::from(sanitize_name(&name)));
    if let Some(username) = u.username.as_deref().filter(|s| !s.is_empty()) {
        m.insert("username".into(), Value::from(sanitize_name(username)));
    }
    m
}

fn user_visible(app: &App, u: &types::User) -> bool {
    visible(app, &Entity::User(Box::new(u.clone())))
}

// ---------------------------------------------------------------------------------------------
// get_contact_birthdays
// ---------------------------------------------------------------------------------------------

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day number from [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// The next birthday on or after `today` (a day number): its year and how many days away it
/// is. A 29 February birthday falls on 28 February in other years.
fn next_birthday(today: i64, month: i64, day: i64) -> (i64, i64) {
    let (year, _, _) = civil_from_days(today);
    for y in [year, year + 1] {
        let d = if month == 2 && day == 29 && !is_leap(y) {
            28
        } else {
            day
        };
        let away = days_from_civil(y, month, d) - today;
        if away >= 0 {
            return (y, away);
        }
    }
    (year + 1, 0)
}

/// The contacts' birthdays as JSON, soonest first.
fn birthdays_reply(app: &App, res: &types::contacts::ContactBirthdays, now: i64) -> String {
    let today = now.div_euclid(DAY);
    let users = users_by_id(&res.users);
    let mut rows = Vec::new();
    for entry in &res.contacts {
        let enums::ContactBirthday::ContactBirthday(c) = entry else {
            continue;
        };
        let enums::Birthday::Birthday(b) = &c.birthday else {
            continue;
        };
        let user = users.get(&c.contact_id).copied();
        if user.is_some_and(|u| !user_visible(app, u)) {
            continue;
        }
        let mut m = user.map_or_else(
            || {
                let mut m = Map::new();
                m.insert("user_id".into(), Value::from(c.contact_id));
                m
            },
            user_fields,
        );
        let year = b.year.filter(|y| *y > 0);
        let date = match year {
            Some(y) => format!("{y:04}-{:02}-{:02}", b.month, b.day),
            None => format!("--{:02}-{:02}", b.month, b.day),
        };
        let (next_year, away) = next_birthday(today, b.month.into(), b.day.into());
        m.insert("birthday".into(), Value::from(date));
        m.insert("days_until".into(), Value::from(away));
        if let Some(y) = year {
            m.insert("turns".into(), Value::from(next_year - i64::from(y)));
        }
        rows.push((away, Value::Object(m)));
    }
    rows.sort_by_key(|(away, _)| *away);
    let list: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    dumps(&json!({"count": list.len(), "birthdays": list}))
}

tool!(get_contact_birthdays, get_contact_birthdays_on, true);

async fn get_contact_birthdays_on(
    app: &App,
    acc: &Account,
    _args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "get_contact_birthdays";
    Ok(
        match acc.client.invoke(&functions::contacts::GetBirthdays).await {
            Ok(enums::contacts::ContactBirthdays::ContactBirthdays(r)) => {
                birthdays_reply(app, &r, now_unix())
            }
            Ok(_) => reply(T, &Fail::Other),
            Err(e) => reply(T, &Fail::from(e)),
        },
    )
}

// ---------------------------------------------------------------------------------------------
// get_top_peers
// ---------------------------------------------------------------------------------------------

/// The categories `get_top_peers` knows, by name.
const TOP_PEER_CATEGORIES: [&str; 9] = [
    "people",
    "groups",
    "channels",
    "bots",
    "inline_bots",
    "calls",
    "forward_users",
    "forward_chats",
    "apps",
];

/// The categories asked for (default people, groups, channels).
fn top_peer_categories(value: &Value) -> Result<Vec<&'static str>, String> {
    let names: Vec<String> = match value {
        Value::Null => return Ok(vec!["people", "groups", "channels"]),
        Value::String(s) => s.split(',').map(str::to_owned).collect(),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| "Error: categories must be a list of names.".to_owned())?,
        _ => return Err("Error: categories must be a list of names.".to_owned()),
    };
    let mut out = Vec::new();
    for name in &names {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        let Some(known) = TOP_PEER_CATEGORIES.iter().find(|c| **c == name) else {
            return Err(format!(
                "Error: Unknown category '{name}'. Use: {}.",
                TOP_PEER_CATEGORIES.join(", ")
            ));
        };
        if !out.contains(known) {
            out.push(*known);
        }
    }
    if out.is_empty() {
        return Err("Error: pass at least one category.".to_owned());
    }
    Ok(out)
}

/// The `contacts.getTopPeers` request for the categories.
fn top_peers_request(categories: &[&str], limit: i32) -> functions::contacts::GetTopPeers {
    let has = |c: &str| categories.contains(&c);
    functions::contacts::GetTopPeers {
        correspondents: has("people"),
        bots_pm: has("bots"),
        bots_inline: has("inline_bots"),
        phone_calls: has("calls"),
        forward_users: has("forward_users"),
        forward_chats: has("forward_chats"),
        groups: has("groups"),
        channels: has("channels"),
        bots_app: has("apps"),
        bots_guestchat: false,
        offset: 0,
        limit,
        hash: 0,
    }
}

fn category_name(c: &enums::TopPeerCategory) -> &'static str {
    use enums::TopPeerCategory as C;
    match c {
        C::Correspondents => "people",
        C::Groups => "groups",
        C::Channels => "channels",
        C::BotsPM => "bots",
        C::BotsInline => "inline_bots",
        C::PhoneCalls => "calls",
        C::ForwardUsers => "forward_users",
        C::ForwardChats => "forward_chats",
        C::BotsApp => "apps",
        _ => "other",
    }
}

/// The top peers by category as JSON, without those the chat policy hides.
fn top_peers_reply(app: &App, res: &types::contacts::TopPeers) -> String {
    let mut entities: HashMap<(u8, i64), Entity> = HashMap::new();
    for u in &res.users {
        if let enums::User::User(u) = u {
            entities.insert((0, u.id), Entity::User(u.clone()));
        }
    }
    for c in &res.chats {
        let e = Entity::Chat(c.clone());
        if let Some((kind, id)) = e.peer() {
            let k = if matches!(kind, tg_session::PeerKind::Chat) {
                1
            } else {
                2
            };
            entities.insert((k, id), e);
        }
    }
    let mut out = Map::new();
    for cat in &res.categories {
        let enums::TopPeerCategoryPeers::TopPeerCategoryPeers(cat) = cat else {
            continue;
        };
        let mut list = Vec::new();
        for peer in &cat.peers {
            let enums::TopPeer::TopPeer(p) = peer else {
                continue;
            };
            let key = match &p.peer {
                enums::Peer::User(u) => (0, u.user_id),
                enums::Peer::Chat(c) => (1, c.chat_id),
                enums::Peer::Channel(c) => (2, c.channel_id),
                _ => continue,
            };
            let Some(entity) = entities.get(&key) else {
                continue;
            };
            if !visible(app, entity) {
                continue;
            }
            let mut m = Map::new();
            m.insert(
                "id".into(),
                entity.marked_id().map_or(Value::Null, Value::from),
            );
            let name = match entity {
                Entity::User(u) => {
                    person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted)
                }
                Entity::Chat(_) => entity_title(entity).unwrap_or("Unknown").to_owned(),
            };
            m.insert("name".into(), Value::from(sanitize_name(&name)));
            let username = match entity {
                Entity::User(u) => u.username.as_deref(),
                Entity::Chat(enums::Chat::Channel(c)) => c.username.as_deref(),
                Entity::Chat(_) => None,
            };
            if let Some(u) = username.filter(|u| !u.is_empty()) {
                m.insert("username".into(), Value::from(sanitize_name(u)));
            }
            m.insert("type".into(), Value::from(entity_type(entity)));
            m.insert(
                "rating".into(),
                serde_json::Number::from_f64(p.rating).map_or(Value::Null, Value::Number),
            );
            list.push(Value::Object(m));
        }
        out.insert(category_name(&cat.category).into(), Value::Array(list));
    }
    dumps(&Value::Object(out))
}

tool!(get_top_peers, get_top_peers_on, true);

async fn get_top_peers_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "get_top_peers";
    let categories = match top_peer_categories(&raw(args, "categories")) {
        Ok(c) => c,
        Err(m) => return Ok(tg_core::errors::validation_refusal(T, &m)),
    };
    let limit = match raw(args, "limit")
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
    {
        Some(n) if (1..=100).contains(&n) => n,
        _ => {
            return Ok(tg_core::errors::validation_refusal(
                T,
                "Error: limit must be between 1 and 100.",
            ));
        }
    };
    let res = acc
        .client
        .invoke(&top_peers_request(&categories, limit))
        .await;
    Ok(match res {
        Ok(enums::contacts::TopPeers::TopPeers(r)) => top_peers_reply(app, &r),
        Ok(enums::contacts::TopPeers::Disabled) => {
            "Top peers are turned off for this account: Telegram does not keep track of the \
             chats you use most (the 'Suggest frequent contacts' setting)."
                .to_owned()
        }
        Ok(_) => reply(T, &Fail::Other),
        Err(e) => reply(T, &Fail::from(e)),
    })
}

// ---------------------------------------------------------------------------------------------
// get_contacts_online
// ---------------------------------------------------------------------------------------------

/// How recently a status says the user was online: larger is more recent.
fn status_rank(status: &enums::UserStatus) -> (u8, i32) {
    use enums::UserStatus as S;
    match status {
        S::Online(s) => (6, s.expires),
        S::Offline(s) => (5, s.was_online),
        S::Recently(_) => (4, 0),
        S::LastWeek(_) => (3, 0),
        S::LastMonth(_) => (2, 0),
        S::Hidden => (1, 0),
        _ => (0, 0),
    }
}

/// The contacts with their status, online first, then by when they were last seen.
fn contacts_online_reply(
    app: &App,
    statuses: &[enums::ContactStatus],
    users: &[enums::User],
    online_only: bool,
) -> String {
    let users = users_by_id(users);
    let mut rows = Vec::new();
    for s in statuses {
        let enums::ContactStatus::ContactStatus(s) = s else {
            continue;
        };
        if online_only && !matches!(s.status, enums::UserStatus::Online(_)) {
            continue;
        }
        let user = users.get(&s.user_id).copied();
        if user.is_some_and(|u| !user_visible(app, u)) {
            continue;
        }
        let mut m = user.map_or_else(
            || {
                let mut m = Map::new();
                m.insert("user_id".into(), Value::from(s.user_id));
                m
            },
            user_fields,
        );
        if let Value::Object(status) = status_record(Some(&s.status)) {
            m.extend(status);
        }
        rows.push((status_rank(&s.status), Value::Object(m)));
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.0));
    let online = rows.iter().filter(|(r, _)| r.0 == 6).count();
    let list: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    dumps(&json!({"online": online, "count": list.len(), "contacts": list}))
}

tool!(get_contacts_online, get_contacts_online_on, true);

async fn get_contacts_online_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "get_contacts_online";
    let online_only: bool = args.get("online_only")?;
    let statuses = match acc.client.invoke(&functions::contacts::GetStatuses).await {
        Ok(s) => s,
        Err(e) => return Ok(reply(T, &Fail::from(e))),
    };
    let users = match acc
        .client
        .invoke(&functions::contacts::GetContacts { hash: 0 })
        .await
    {
        Ok(enums::contacts::Contacts::Contacts(c)) => c.users,
        Ok(_) => Vec::new(),
        Err(e) => return Ok(reply(T, &Fail::from(e))),
    };
    Ok(contacts_online_reply(app, &statuses, &users, online_only))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Accounts;
    use crate::tools::test_users::{channel, user};

    fn app(blocked: &str) -> App {
        let blocked = blocked.to_owned();
        App::from_env(Accounts::default(), move |k| match k {
            "TELEGRAM_BLOCKED_CHAT_IDS" => Some(blocked.clone()),
            "TELEGRAM_ALIASES_FILE" => Some("/nonexistent/aliases.json".to_owned()),
            _ => None,
        })
    }

    #[test]
    fn calendar() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2024, 2, 29), 19_782);
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        let today = days_from_civil(2026, 12, 16);
        assert_eq!(next_birthday(today, 12, 16), (2026, 0));
        assert_eq!(next_birthday(today, 12, 31), (2026, 15));
        assert_eq!(next_birthday(today, 1, 1), (2027, 16));
        // 2027 is not a leap year: 28 February.
        assert_eq!(next_birthday(today, 2, 29), (2027, 74));
    }

    #[test]
    fn birthdays() {
        let now = days_from_civil(2026, 12, 16) * DAY + 3_600;
        let contact = |id: i64, day: i32, month: i32, year: Option<i32>| {
            enums::ContactBirthday::ContactBirthday(Box::new(types::ContactBirthday {
                contact_id: id,
                birthday: enums::Birthday::Birthday(Box::new(types::Birthday { day, month, year })),
            }))
        };
        let res = types::contacts::ContactBirthdays {
            contacts: vec![
                contact(1, 2, 1, Some(1990)),
                contact(2, 20, 12, None),
                contact(3, 17, 12, None),
            ],
            users: vec![
                enums::User::User(Box::new(user(1, "Ann", Some("ann")))),
                enums::User::User(Box::new(user(2, "Bob", None))),
                enums::User::User(Box::new(user(3, "Hidden", None))),
            ],
        };
        let out: Value = serde_json::from_str(&birthdays_reply(&app("3"), &res, now)).unwrap();
        assert_eq!(out["count"], json!(2));
        assert_eq!(out["birthdays"][0]["name"], json!("Bob"));
        assert_eq!(out["birthdays"][0]["birthday"], json!("--12-20"));
        assert_eq!(out["birthdays"][0]["days_until"], json!(4));
        assert_eq!(out["birthdays"][0].get("turns"), None);
        assert_eq!(out["birthdays"][1]["birthday"], json!("1990-01-02"));
        assert_eq!(out["birthdays"][1]["days_until"], json!(17));
        assert_eq!(out["birthdays"][1]["turns"], json!(37));
    }

    #[test]
    fn top_peer_requests() {
        assert_eq!(
            top_peer_categories(&Value::Null),
            Ok(vec!["people", "groups", "channels"])
        );
        assert_eq!(
            top_peer_categories(&json!(["Bots", "calls", "bots"])),
            Ok(vec!["bots", "calls"])
        );
        assert_eq!(
            top_peer_categories(&json!("people, apps")),
            Ok(vec!["people", "apps"])
        );
        assert!(top_peer_categories(&json!(["friends"])).is_err());
        assert!(top_peer_categories(&json!([])).is_err());
        let req = top_peers_request(&["people", "channels"], 5);
        assert!(req.correspondents && req.channels);
        assert!(!req.groups && !req.bots_pm && !req.phone_calls);
        assert_eq!(req.limit, 5);
        assert_eq!(req.hash, 0);
    }

    #[test]
    fn top_peer_listing() {
        let top = |peer: enums::Peer, rating: f64| {
            enums::TopPeer::TopPeer(Box::new(types::TopPeer { peer, rating }))
        };
        let res = types::contacts::TopPeers {
            categories: vec![
                enums::TopPeerCategoryPeers::TopPeerCategoryPeers(Box::new(
                    types::TopPeerCategoryPeers {
                        category: enums::TopPeerCategory::Correspondents,
                        count: 2,
                        peers: vec![
                            top(
                                enums::Peer::User(Box::new(types::PeerUser { user_id: 1 })),
                                0.5,
                            ),
                            top(
                                enums::Peer::User(Box::new(types::PeerUser { user_id: 2 })),
                                0.25,
                            ),
                        ],
                    },
                )),
                enums::TopPeerCategoryPeers::TopPeerCategoryPeers(Box::new(
                    types::TopPeerCategoryPeers {
                        category: enums::TopPeerCategory::Channels,
                        count: 1,
                        peers: vec![top(
                            enums::Peer::Channel(Box::new(types::PeerChannel { channel_id: 11 })),
                            1.0,
                        )],
                    },
                )),
            ],
            chats: vec![channel(11, "News", Some("news"), false)],
            users: vec![
                enums::User::User(Box::new(user(1, "Ann", Some("ann")))),
                enums::User::User(Box::new(user(2, "Blocked", None))),
            ],
        };
        let out: Value = serde_json::from_str(&top_peers_reply(&app("2"), &res)).unwrap();
        assert_eq!(out["people"].as_array().unwrap().len(), 1);
        assert_eq!(out["people"][0]["id"], json!(1));
        assert_eq!(out["people"][0]["rating"], json!(0.5));
        assert_eq!(out["channels"][0]["id"], json!(-1_000_000_000_011_i64));
        assert_eq!(out["channels"][0]["username"], json!("news"));
    }

    #[test]
    fn contacts_online() {
        let status = |user_id: i64, status: enums::UserStatus| {
            enums::ContactStatus::ContactStatus(Box::new(types::ContactStatus { user_id, status }))
        };
        let statuses = vec![
            status(
                1,
                enums::UserStatus::Offline(Box::new(types::UserStatusOffline {
                    was_online: 1_700_000_000,
                })),
            ),
            status(
                2,
                enums::UserStatus::Online(Box::new(types::UserStatusOnline {
                    expires: 1_700_000_300,
                })),
            ),
            status(
                3,
                enums::UserStatus::Recently(Box::new(types::UserStatusRecently { by_me: false })),
            ),
            status(
                4,
                enums::UserStatus::Online(Box::new(types::UserStatusOnline {
                    expires: 1_700_000_300,
                })),
            ),
        ];
        let users = vec![
            enums::User::User(Box::new(user(1, "Ann", None))),
            enums::User::User(Box::new(user(2, "Bob", None))),
            enums::User::User(Box::new(user(3, "Cid", None))),
            enums::User::User(Box::new(user(4, "Blocked", None))),
        ];
        let out: Value =
            serde_json::from_str(&contacts_online_reply(&app("4"), &statuses, &users, false))
                .unwrap();
        assert_eq!(out["online"], json!(1));
        assert_eq!(out["count"], json!(3));
        assert_eq!(out["contacts"][0]["name"], json!("Bob"));
        assert_eq!(out["contacts"][0]["status"], json!("online"));
        assert_eq!(out["contacts"][1]["status"], json!("offline"));
        assert_eq!(out["contacts"][2]["status"], json!("recently"));
        let online: Value =
            serde_json::from_str(&contacts_online_reply(&app(""), &statuses, &users, true))
                .unwrap();
        assert_eq!(online["count"], json!(2));
    }
}
