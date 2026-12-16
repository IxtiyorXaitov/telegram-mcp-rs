//! Chat settings and chat list actions: notification settings, pinning, the unread mark,
//! auto-delete, spam reports and similar channels.

use serde_json::{Map, Value, json};
use tg_client::Entity;
use tg_client::entity::input_channel_of;
use tg_core::json as jsonfmt;
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::sanitize_name;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::groups::{Fail, check_arg, entity_title, fail_reply, raw, reply, resolve};
use super::when::{Span, describe_span, now_unix, span_arg};
use crate::app::{App, Target, account_arg, core_entity, entity_type, with_account};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_notify_settings", get_notify_settings)?;
    reg.register("pin_chat", pin_chat)?;
    reg.register("mark_chat_unread", mark_chat_unread)?;
    reg.register("set_auto_delete", set_auto_delete)?;
    reg.register("report_spam", report_spam)?;
    reg.register("get_similar_channels", get_similar_channels)?;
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

/// Resolves a validated chat or user argument, or returns the error reply.
macro_rules! entity {
    ($app:expr, $acc:expr, $tool:expr, $target:expr) => {
        match resolve($app, $acc, $target).await {
            Ok(e) => e,
            Err(f) => return Ok(reply($tool, &f)),
        }
    };
}

/// The input peer of an entity.
fn input_peer(e: &Entity) -> Result<enums::InputPeer, Fail> {
    e.input_peer().ok_or(Fail::Other)
}

/// The chat list entry of a peer.
fn dialog_peer(peer: enums::InputPeer) -> enums::InputDialogPeer {
    enums::InputDialogPeer::InputDialogPeer(Box::new(types::InputDialogPeer { peer }))
}

/// Whether the chat policy lets a listed chat or user be shown.
pub(crate) fn visible(app: &App, e: &Entity) -> bool {
    let core = core_entity(e);
    let id = e.marked_id().unwrap_or(core.id);
    app.policy
        .is_allowed(Some(ChatIdent::Int(id)), Some(&core), PolicyAction::Read)
}

/// The tool's reply as indented JSON.
fn dumps(v: &Value) -> String {
    jsonfmt::dumps_indent2(v).unwrap_or_default()
}

/// The error reply with the tool's own message.
fn refusal(tool: &str, message: &str) -> String {
    tg_core::errors::validation_refusal(tool, message)
}

// ---------------------------------------------------------------------------------------------
// get_notify_settings
// ---------------------------------------------------------------------------------------------

/// The name of a notification sound.
fn sound_name(s: &enums::NotificationSound) -> Value {
    match s {
        enums::NotificationSound::Default => Value::from("default"),
        enums::NotificationSound::None => Value::from("none"),
        enums::NotificationSound::Local(l) => Value::from(sanitize_name(&l.title)),
        enums::NotificationSound::Ringtone(r) => Value::from(format!("ringtone:{}", r.id)),
        _ => Value::Null,
    }
}

/// Notification settings as JSON; `null` fields follow the default for that kind of chat.
fn notify_record(settings: &enums::PeerNotifySettings, now: i64) -> Value {
    let enums::PeerNotifySettings::PeerNotifySettings(s) = settings else {
        return Value::Null;
    };
    let until = s.mute_until.map(i64::from);
    let mute_until = match until {
        None => Value::Null,
        Some(t) if t >= i64::from(i32::MAX) => Value::from("forever"),
        Some(t) if t <= now => Value::from(0),
        Some(t) => Value::from(isoformat_utc(t)),
    };
    let sound = s
        .other_sound
        .as_ref()
        .or(s.android_sound.as_ref())
        .or(s.ios_sound.as_ref())
        .map_or(Value::Null, sound_name);
    json!({
        "muted": until.is_some_and(|t| t > now),
        "mute_until": mute_until,
        "show_previews": s.show_previews,
        "silent": s.silent,
        "sound": sound,
        "stories_muted": s.stories_muted,
    })
}

tool!(get_notify_settings, get_notify_settings_on, true);

async fn get_notify_settings_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "get_notify_settings";
    let now = now_unix();
    if args.is_null("chat_id") {
        let mut out = Map::new();
        for (name, peer) in [
            ("private_chats", enums::InputNotifyPeer::InputNotifyUsers),
            ("groups", enums::InputNotifyPeer::InputNotifyChats),
            ("channels", enums::InputNotifyPeer::InputNotifyBroadcasts),
        ] {
            match acc
                .client
                .invoke(&functions::account::GetNotifySettings { peer })
                .await
            {
                Ok(s) => {
                    out.insert(name.into(), notify_record(&s, now));
                }
                Err(e) => return Ok(reply(T, &Fail::from(e))),
            }
        }
        return Ok(dumps(&Value::Object(out)));
    }
    let chat = arg!(app, acc, T, args, "chat_id", true);
    let entity = entity!(app, acc, T, &chat);
    let res: Result<enums::PeerNotifySettings, Fail> = async {
        let peer = enums::InputNotifyPeer::InputNotifyPeer(Box::new(types::InputNotifyPeer {
            peer: input_peer(&entity)?,
        }));
        Ok(acc
            .client
            .invoke(&functions::account::GetNotifySettings { peer })
            .await?)
    }
    .await;
    Ok(match res {
        Ok(s) => {
            let mut record = notify_record(&s, now);
            if let Value::Object(m) = &mut record {
                m.insert("chat_id".into(), Value::from(chat.to_string()));
            }
            dumps(&record)
        }
        Err(f) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// pin_chat, mark_chat_unread
// ---------------------------------------------------------------------------------------------

/// The `messages.toggleDialogPin` request.
fn pin_request(peer: enums::InputPeer, pinned: bool) -> functions::messages::ToggleDialogPin {
    functions::messages::ToggleDialogPin {
        pinned,
        peer: dialog_peer(peer),
    }
}

tool!(pin_chat, pin_chat_on, false);

async fn pin_chat_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "pin_chat";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let pinned: bool = args.get("pinned")?;
    let entity = entity!(app, acc, T, &chat);
    let res: Result<(), Fail> = async {
        acc.client
            .invoke(&pin_request(input_peer(&entity)?, pinned))
            .await?;
        Ok(())
    }
    .await;
    Ok(match res {
        Ok(()) if pinned => format!("Chat {chat} pinned."),
        Ok(()) => format!("Chat {chat} unpinned."),
        Err(f) if f.is("PinnedDialogsTooMuchError") => refusal(
            T,
            "Error: Too many pinned chats. Unpin one first; Telegram Premium raises the limit.",
        ),
        Err(f) => reply(T, &f),
    })
}

/// The `messages.markDialogUnread` request.
fn unread_request(peer: enums::InputPeer, unread: bool) -> functions::messages::MarkDialogUnread {
    functions::messages::MarkDialogUnread {
        unread,
        parent_peer: None,
        peer: dialog_peer(peer),
    }
}

tool!(mark_chat_unread, mark_chat_unread_on, false);

async fn mark_chat_unread_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "mark_chat_unread";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let unread: bool = args.get("unread")?;
    let entity = entity!(app, acc, T, &chat);
    let res: Result<(), Fail> = async {
        acc.client
            .invoke(&unread_request(input_peer(&entity)?, unread))
            .await?;
        Ok(())
    }
    .await;
    Ok(match res {
        Ok(()) if unread => format!("Chat {chat} marked as unread."),
        Ok(()) => format!("Unread mark removed from chat {chat}."),
        Err(f) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// set_auto_delete
// ---------------------------------------------------------------------------------------------

/// The auto-delete period in seconds; 0 turns it off.
fn ttl_period(value: &Value) -> Result<i32, String> {
    match span_arg(value, "period")? {
        None => Err(
            "Error: period is required (seconds, a duration such as '1d', '1w', \
                     '1mo', or 'off')."
                .to_owned(),
        ),
        Some(Span::Forever) => Ok(0),
        Some(Span::Seconds(s)) => i32::try_from(s)
            .ok()
            .filter(|s| *s >= 0)
            .ok_or_else(|| "Error: period must be between 0 and 2147483647 seconds.".to_owned()),
    }
}

/// The reply after changing auto-delete; `chat` is `None` for the default of new chats.
fn auto_delete_message(chat: Option<&Target>, period: i32) -> String {
    let after = describe_span(i64::from(period));
    match (chat, period) {
        (Some(c), 0) => format!("Auto-delete turned off for chat {c}."),
        (Some(c), _) => {
            format!("New messages in chat {c} are now deleted automatically after {after}.")
        }
        (None, 0) => "Auto-delete turned off for new chats.".to_owned(),
        (None, _) => format!(
            "Messages in chats you start from now on are deleted automatically after {after}."
        ),
    }
}

tool!(set_auto_delete, set_auto_delete_on, false);

async fn set_auto_delete_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "set_auto_delete";
    let period = match ttl_period(&raw(args, "period")) {
        Ok(p) => p,
        Err(m) => return Ok(refusal(T, &m)),
    };
    if args.is_null("chat_id") {
        let res = acc
            .client
            .invoke(&functions::messages::SetDefaultHistoryTTL { period })
            .await;
        return Ok(match res {
            Ok(_) => auto_delete_message(None, period),
            Err(e) => reply(T, &Fail::from(e)),
        });
    }
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let entity = entity!(app, acc, T, &chat);
    let res: Result<(), Fail> = async {
        let updates = acc
            .client
            .invoke(&functions::messages::SetHistoryTTL {
                peer: input_peer(&entity)?,
                period,
            })
            .await?;
        acc.client.feed_own_updates(&updates);
        Ok(())
    }
    .await;
    Ok(match res {
        Ok(()) => auto_delete_message(Some(&chat), period),
        Err(f) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// report_spam
// ---------------------------------------------------------------------------------------------

/// A spam report: the whole chat, or one member's messages in a supergroup.
#[derive(Debug, PartialEq)]
enum SpamReport {
    Chat(functions::messages::ReportSpam),
    Member(functions::channels::ReportSpam),
}

/// The report for `chat`, or for `member`'s messages `ids` in it.
fn spam_report(chat: &Entity, member: Option<&Entity>, ids: &[i32]) -> Result<SpamReport, String> {
    let peer = chat
        .input_peer()
        .ok_or_else(|| "Error: this chat cannot be reported.".to_owned())?;
    let Some(member) = member else {
        if !ids.is_empty() {
            return Err(
                "Error: message_ids needs user_id: name the member who sent them.".to_owned(),
            );
        }
        return Ok(SpamReport::Chat(functions::messages::ReportSpam { peer }));
    };
    let supergroup = matches!(chat, Entity::Chat(enums::Chat::Channel(c)) if c.megagroup);
    let channel = input_channel_of(&peer)
        .filter(|_| supergroup)
        .ok_or_else(|| {
            "Error: reporting a member's messages works only in supergroups.".to_owned()
        })?;
    if ids.is_empty() {
        return Err("Error: pass message_ids: the member's messages to report.".to_owned());
    }
    let participant = member
        .input_peer()
        .ok_or_else(|| "Error: this member cannot be reported.".to_owned())?;
    Ok(SpamReport::Member(functions::channels::ReportSpam {
        channel,
        participant,
        id: ids.to_vec(),
    }))
}

/// The `message_ids` argument.
fn message_ids(args: &Args) -> Result<Vec<i32>, String> {
    match raw(args, "message_ids") {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|v| {
                v.as_i64()
                    .and_then(|i| i32::try_from(i).ok())
                    .filter(|i| *i > 0)
            })
            .collect::<Option<Vec<i32>>>()
            .ok_or_else(|| "Error: message_ids must be positive message IDs.".to_owned()),
        _ => Err("Error: message_ids must be a list of message IDs.".to_owned()),
    }
}

tool!(report_spam, report_spam_on, false);

async fn report_spam_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "report_spam";
    let chat = arg!(app, acc, T, args, "chat_id", false);
    let ids = match message_ids(args) {
        Ok(ids) => ids,
        Err(m) => return Ok(refusal(T, &m)),
    };
    let user = if args.is_null("user_id") {
        None
    } else {
        Some(arg!(app, acc, T, args, "user_id", false))
    };
    let entity = entity!(app, acc, T, &chat);
    let member = match &user {
        Some(u) => Some(entity!(app, acc, T, u)),
        None => None,
    };
    let report = match spam_report(&entity, member.as_ref(), &ids) {
        Ok(r) => r,
        Err(m) => return Ok(refusal(T, &m)),
    };
    let res = match &report {
        SpamReport::Chat(r) => acc.client.invoke(r).await.map(|_| ()),
        SpamReport::Member(r) => acc.client.invoke(r).await.map(|_| ()),
    };
    Ok(match (res, &user) {
        (Ok(()), None) => format!("Chat {chat} reported as spam."),
        (Ok(()), Some(u)) => format!(
            "Reported {} message(s) of user {u} in chat {chat} as spam.",
            ids.len()
        ),
        (Err(e), _) => fail_reply(T, &Fail::from(e), tg_core::errors::CodePrefix::Auto, None),
    })
}

// ---------------------------------------------------------------------------------------------
// get_similar_channels
// ---------------------------------------------------------------------------------------------

/// A recommended channel as JSON.
fn channel_record(c: &enums::Chat) -> Option<Value> {
    let entity = Entity::Chat(c.clone());
    let mut m = Map::new();
    m.insert("id".into(), Value::from(entity.marked_id()?));
    m.insert(
        "title".into(),
        Value::from(sanitize_name(entity_title(&entity).unwrap_or("Unknown"))),
    );
    m.insert("type".into(), Value::from(entity_type(&entity)));
    if let enums::Chat::Channel(ch) = c {
        if let Some(u) = ch.username.as_deref().filter(|u| !u.is_empty()) {
            m.insert("username".into(), Value::from(sanitize_name(u)));
        }
        if let Some(n) = ch.participants_count {
            m.insert("subscribers".into(), Value::from(n));
        }
    }
    Some(Value::Object(m))
}

/// The reply listing recommended channels, without those the chat policy hides.
fn similar_channels_reply(app: &App, chats: &enums::messages::Chats) -> String {
    let (list, total) = match chats {
        enums::messages::Chats::Chats(c) => (&c.chats, None),
        enums::messages::Chats::Slice(c) => (&c.chats, Some(c.count)),
        _ => return dumps(&json!({"channels": [], "count": 0})),
    };
    let records: Vec<Value> = list
        .iter()
        .filter(|c| visible(app, &Entity::Chat((*c).clone())))
        .filter_map(channel_record)
        .collect();
    let mut out = Map::new();
    out.insert("count".into(), Value::from(records.len()));
    if let Some(total) = total {
        out.insert("total".into(), Value::from(total));
        let shown = i32::try_from(list.len()).unwrap_or(i32::MAX);
        out.insert("more_with_premium".into(), Value::from(total > shown));
    }
    out.insert("channels".into(), Value::Array(records));
    dumps(&Value::Object(out))
}

tool!(get_similar_channels, get_similar_channels_on, true);

async fn get_similar_channels_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "get_similar_channels";
    let channel = if args.is_null("chat_id") {
        None
    } else {
        let chat = arg!(app, acc, T, args, "chat_id", true);
        let entity = entity!(app, acc, T, &chat);
        let channel = entity.input_peer().as_ref().and_then(input_channel_of);
        if channel.is_none() {
            return Ok(refusal(
                T,
                "Error: similar channels are only suggested for channels.",
            ));
        }
        channel
    };
    let res = acc
        .client
        .invoke(&functions::channels::GetChannelRecommendations { channel })
        .await;
    Ok(match res {
        Ok(chats) => similar_channels_reply(app, &chats),
        Err(e) => reply(T, &Fail::from(e)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Accounts;
    use crate::tools::test_users::{basic_chat, channel, user};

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

    #[test]
    fn notify_settings_record() {
        let now = 1_700_000_000;
        let settings = |mute_until, sound| {
            enums::PeerNotifySettings::PeerNotifySettings(Box::new(types::PeerNotifySettings {
                show_previews: Some(false),
                silent: None,
                mute_until,
                ios_sound: None,
                android_sound: None,
                other_sound: sound,
                stories_muted: None,
                stories_hide_sender: None,
                stories_ios_sound: None,
                stories_android_sound: None,
                stories_other_sound: None,
            }))
        };
        let forever = notify_record(&settings(Some(i32::MAX), None), now);
        assert_eq!(forever["muted"], json!(true));
        assert_eq!(forever["mute_until"], json!("forever"));
        assert_eq!(forever["show_previews"], json!(false));
        assert_eq!(forever["sound"], Value::Null);
        let later = notify_record(
            &settings(Some(1_700_003_600), Some(enums::NotificationSound::None)),
            now,
        );
        assert_eq!(later["mute_until"], json!("2023-11-14T23:13:20+00:00"));
        assert_eq!(later["sound"], json!("none"));
        let past = notify_record(&settings(Some(5), None), now);
        assert_eq!(past["muted"], json!(false));
        assert_eq!(past["mute_until"], json!(0));
        let default = notify_record(&settings(None, None), now);
        assert_eq!(default["muted"], json!(false));
        assert_eq!(default["mute_until"], Value::Null);
    }

    #[test]
    fn pin_and_unread_requests() {
        let peer = enums::InputPeer::Chat(Box::new(types::InputPeerChat { chat_id: 9 }));
        let pinned = pin_request(peer.clone(), true);
        assert!(pinned.pinned);
        assert_eq!(pinned.peer, dialog_peer(peer.clone()));
        assert!(!pin_request(peer.clone(), false).pinned);
        let unread = unread_request(peer.clone(), true);
        assert!(unread.unread);
        assert_eq!(unread.parent_peer, None);
        assert!(!unread_request(peer, false).unread);
    }

    #[test]
    fn auto_delete_periods() {
        assert_eq!(ttl_period(&json!("1w")), Ok(604_800));
        assert_eq!(ttl_period(&json!(86_400)), Ok(86_400));
        assert_eq!(ttl_period(&json!("off")), Ok(0));
        assert_eq!(ttl_period(&json!(0)), Ok(0));
        assert!(ttl_period(&json!(-5)).is_err());
        assert!(ttl_period(&Value::Null).is_err());
        assert_eq!(
            auto_delete_message(Some(&Target::Id(5)), 604_800),
            "New messages in chat 5 are now deleted automatically after 1 week."
        );
        assert_eq!(
            auto_delete_message(None, 0),
            "Auto-delete turned off for new chats."
        );
        assert_eq!(
            auto_delete_message(None, 86_400),
            "Messages in chats you start from now on are deleted automatically after 1 day."
        );
    }

    #[test]
    fn spam_reports() {
        let group = Entity::Chat(channel(10, "Group", None, true));
        let broadcast = Entity::Chat(channel(11, "News", None, false));
        let spammer = Entity::User(Box::new(user(7, "Spam", None)));
        let SpamReport::Chat(r) = spam_report(&spammer, None, &[]).unwrap() else {
            panic!("expected a chat report");
        };
        assert_eq!(r.peer, spammer.input_peer().unwrap());
        let SpamReport::Member(r) = spam_report(&group, Some(&spammer), &[3, 4]).unwrap() else {
            panic!("expected a member report");
        };
        assert_eq!(r.id, vec![3, 4]);
        assert_eq!(r.participant, spammer.input_peer().unwrap());
        assert!(spam_report(&broadcast, Some(&spammer), &[3]).is_err());
        assert!(spam_report(&group, Some(&spammer), &[]).is_err());
        assert!(spam_report(&group, None, &[3]).is_err());
        assert_eq!(
            message_ids(&args(json!({"message_ids": [1, 2]}))),
            Ok(vec![1, 2])
        );
        assert!(message_ids(&args(json!({"message_ids": [0]}))).is_err());
        assert_eq!(message_ids(&args(json!({"message_ids": null}))), Ok(vec![]));
    }

    #[test]
    fn similar_channels_hide_blocked() {
        let app = app("-1000000000012");
        let chats = enums::messages::Chats::Slice(Box::new(types::messages::ChatsSlice {
            count: 30,
            chats: vec![
                channel(11, "News", Some("news"), false),
                channel(12, "Hidden", None, false),
                basic_chat(5, "Group"),
            ],
        }));
        let out: Value = serde_json::from_str(&similar_channels_reply(&app, &chats)).unwrap();
        assert_eq!(out["count"], json!(2));
        assert_eq!(out["total"], json!(30));
        assert_eq!(out["more_with_premium"], json!(true));
        assert_eq!(out["channels"][0]["id"], json!(-1_000_000_000_011_i64));
        assert_eq!(out["channels"][0]["username"], json!("news"));
        assert_eq!(out["channels"][1]["id"], json!(-5));
    }

    #[tokio::test]
    async fn blocked_chats_are_refused() {
        let app = std::sync::Arc::new(app("-5, @spam"));
        let mut reg = ToolRegistry::<App>::new();
        register(&mut reg).unwrap();
        let wrapped = crate::app::with_call_scope(&reg);
        for (tool, call) in [
            ("get_notify_settings", json!({"chat_id": -5})),
            ("pin_chat", json!({"chat_id": "@spam", "pinned": true})),
            ("mark_chat_unread", json!({"chat_id": -5, "unread": true})),
            ("set_auto_delete", json!({"chat_id": -5, "period": "1d"})),
            ("report_spam", json!({"chat_id": 6, "user_id": -5})),
            ("get_similar_channels", json!({"chat_id": "@spam"})),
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
