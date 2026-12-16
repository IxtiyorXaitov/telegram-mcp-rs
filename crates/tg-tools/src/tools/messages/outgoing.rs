//! More ways to send: `send_scheduled_now`, `reschedule_message`, `send_location` and
//! `send_dice`.

use tg_client::ResolveError;
use tg_client::text::ParseMode;
use tg_core::format::is_rich_parse_mode;
use tg_core::policy::PolicyAction;
use tg_core::strconv;
use tg_core::time::DateTime;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::common::raw_arg;
use super::insights::{
    input_of, message_id_arg, message_ids_arg, open_chat, opt_topic_arg, rpc_message,
};
use super::send::{
    append_first_sent_message_id, explicit_parse_mode, opt_schedule, parse_text, random_id,
    reply_to_message,
};
use crate::app::{App, account_arg, error_reply, with_account};

/// Registers the tools of this file.
pub(super) fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("send_scheduled_now", send_scheduled_now)?;
    reg.register("reschedule_message", reschedule_message)?;
    reg.register("send_location", send_location)?;
    reg.register("send_dice", send_dice)?;
    Ok(())
}

/// The ids of the messages an answer created or changed.
fn message_ids_in(updates: &enums::Updates) -> Vec<i32> {
    let list: &[enums::Update] = match updates {
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        enums::Updates::UpdateShortSentMessage(s) => return vec![s.id],
        _ => return Vec::new(),
    };
    let mut ids: Vec<i32> = list
        .iter()
        .filter_map(|u| match u {
            enums::Update::NewMessage(u) => Some(&u.message),
            enums::Update::NewChannelMessage(u) => Some(&u.message),
            _ => None,
        })
        .filter_map(|m| match m {
            enums::Message::Message(m) => Some(m.id),
            enums::Message::Service(m) => Some(m.id),
            _ => None,
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// A list of ids as `[1, 2]`.
fn id_list(ids: &[i32]) -> String {
    let parts: Vec<String> = ids.iter().map(ToString::to_string).collect();
    format!("[{}]", parts.join(", "))
}

// ---------------------------------------------------------------------------------------------
// send_scheduled_now
// ---------------------------------------------------------------------------------------------

async fn send_scheduled_now(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), false, |acc| async move {
        const TOOL: &str = "send_scheduled_now";
        let ids = match message_ids_arg(args, "message_ids") {
            Ok(ids) => ids,
            Err(reply) => return Ok(reply),
        };
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Write).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let result = async {
            let updates = acc
                .client
                .invoke(&functions::messages::SendScheduledMessages {
                    peer: input_of(&entity)?,
                    id: ids.clone(),
                })
                .await?;
            acc.client.feed_own_updates(&updates);
            let sent = message_ids_in(&updates);
            let note = if sent.is_empty() {
                String::new()
            } else {
                format!(" New message IDs: {}.", id_list(&sent))
            };
            Ok::<_, ResolveError>(format!(
                "Sent {} scheduled message(s) in chat {target} now.{note}",
                ids.len()
            ))
        }
        .await;
        Ok(result.unwrap_or_else(|e| match rpc_message(&e) {
            Some("MESSAGE_ID_INVALID" | "MSG_ID_INVALID") => format!(
                "Error: Not all of {} are scheduled messages of chat {target}; see \
                 get_scheduled_messages. Nothing was sent.",
                id_list(&ids)
            ),
            _ => error_reply(TOOL, &e),
        }))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// reschedule_message
// ---------------------------------------------------------------------------------------------

/// The `messages.editMessage` request that moves a scheduled message and optionally replaces
/// its text.
fn reschedule_request(
    peer: enums::InputPeer,
    id: i32,
    date: i32,
    text: Option<(String, Vec<enums::MessageEntity>)>,
) -> functions::messages::EditMessage {
    let (message, entities) = match text {
        Some((t, e)) => (Some(t), Some(e)),
        None => (None, None),
    };
    functions::messages::EditMessage {
        no_webpage: false,
        invert_media: false,
        peer,
        id,
        message,
        media: None,
        reply_markup: None,
        entities,
        schedule_date: Some(date),
        schedule_repeat_period: None,
        quick_reply_shortcut_id: None,
        rich_message: None,
    }
}

/// The parse mode of `reschedule_message`: Markdown by default, `plain` for verbatim text.
/// `Err` is the reply.
fn reschedule_mode(parse_mode: Option<&str>) -> Result<Option<ParseMode>, String> {
    match parse_mode.filter(|p| !p.is_empty()) {
        None => Ok(Some(ParseMode::Markdown)),
        Some(p) if strconv::lower(p) == "plain" => Ok(None),
        Some(p) if is_rich_parse_mode(&strconv::lower(p)) => Err(format!(
            "Error: parse_mode='{p}' is not supported for scheduled messages. Use 'md', 'html' \
             or 'plain'."
        )),
        Some(p) => explicit_parse_mode(Some(p))
            .map_err(|_| format!("Error: Unknown parse_mode '{p}'. Use 'md', 'html' or 'plain'.")),
    }
}

/// The scheduled date of a scheduled message, `None` when there is no such message.
async fn scheduled_date(
    acc: &crate::runtime::Account,
    peer: &enums::InputPeer,
    id: i32,
) -> Result<Option<i32>, ResolveError> {
    let answer = acc
        .client
        .invoke(&functions::messages::GetScheduledMessages {
            peer: peer.clone(),
            id: vec![id],
        })
        .await?;
    let messages = super::insights::messages_of(answer, Some(peer));
    Ok(messages
        .iter()
        .find(|m| m.id() == id)
        .map(tg_client::Message::date))
}

async fn reschedule_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), false, |acc| async move {
        const TOOL: &str = "reschedule_message";
        let message_id = match message_id_arg(args, "message_id") {
            Ok(m) => m,
            Err(reply) => return Ok(reply),
        };
        let new_text: Option<String> = args.get("new_text")?;
        let parse_mode: Option<String> = args.get("parse_mode")?;
        let schedule = match opt_schedule(&raw_arg(args, "schedule_date")) {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        };
        if schedule.is_none() && new_text.is_none() {
            return Ok("Error: Pass schedule_date, new_text or both.".to_owned());
        }
        let mode = match reschedule_mode(parse_mode.as_deref()) {
            Ok(m) => m,
            Err(reply) => return Ok(reply),
        };
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Write).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let not_scheduled = || {
            format!(
                "Error: Message {message_id} is not a scheduled message of chat {target}; see \
                 get_scheduled_messages."
            )
        };
        let result = async {
            let peer = input_of(&entity)?;
            let date = match &schedule {
                Some(dt) => i32::try_from(dt.msg_timestamp()).unwrap_or(i32::MAX),
                None => match scheduled_date(&acc, &peer, message_id).await? {
                    Some(d) => d,
                    None => return Ok(not_scheduled()),
                },
            };
            let text = match &new_text {
                Some(t) => Some(parse_text(&acc, t, mode).await?),
                None => None,
            };
            let req = reschedule_request(peer, message_id, date, text);
            let updates = acc.client.invoke(&req).await?;
            acc.client.feed_own_updates(&updates);
            let when = DateTime::utc(i64::from(date), 0).isoformat();
            Ok::<_, ResolveError>(match (&schedule, &new_text) {
                (Some(_), Some(_)) => format!(
                    "Scheduled message {message_id} in chat {target} now goes out at {when} \
                     with the new text."
                ),
                (Some(_), None) => format!(
                    "Scheduled message {message_id} in chat {target} now goes out at {when}."
                ),
                _ => format!(
                    "Scheduled message {message_id} in chat {target} has the new text; it still \
                     goes out at {when}."
                ),
            })
        }
        .await;
        Ok(result.unwrap_or_else(|e| match rpc_message(&e) {
            Some("MESSAGE_ID_INVALID" | "MSG_ID_INVALID") => not_scheduled(),
            Some("MESSAGE_NOT_MODIFIED") => format!(
                "Scheduled message {message_id} not modified: the date and text are the same as \
                 before."
            ),
            _ => error_reply(TOOL, &e),
        }))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// send_location / send_dice
// ---------------------------------------------------------------------------------------------

/// The `messages.sendMedia` request for one media item.
fn media_request(
    peer: enums::InputPeer,
    media: enums::InputMedia,
    topic_id: Option<i32>,
    silent: bool,
) -> functions::messages::SendMedia {
    functions::messages::SendMedia {
        silent,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        peer,
        reply_to: topic_id.map(reply_to_message),
        media,
        message: String::new(),
        random_id: random_id(),
        reply_markup: None,
        entities: None,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
    }
}

/// Shortest and longest live location period Telegram accepts, in seconds.
const LIVE_PERIOD: std::ops::RangeInclusive<i64> = 60..=86_400;

/// The media of a location: a point, a venue when `title` is set, or a live location when
/// `live_period` is set. `Err` is the reply.
fn location_media(
    latitude: f64,
    longitude: f64,
    title: Option<&str>,
    address: Option<&str>,
    live_period: Option<i64>,
) -> Result<enums::InputMedia, String> {
    if !latitude.is_finite() || !(-90.0..=90.0).contains(&latitude) {
        return Err("Error: latitude must be between -90 and 90.".to_owned());
    }
    if !longitude.is_finite() || !(-180.0..=180.0).contains(&longitude) {
        return Err("Error: longitude must be between -180 and 180.".to_owned());
    }
    let point = enums::InputGeoPoint::InputGeoPoint(Box::new(types::InputGeoPoint {
        lat: latitude,
        long: longitude,
        accuracy_radius: None,
    }));
    let title = title.map(str::trim).filter(|t| !t.is_empty());
    let address = address.map(str::trim).filter(|a| !a.is_empty());
    if let Some(period) = live_period {
        if title.is_some() || address.is_some() {
            return Err(
                "Error: A live location cannot have a title or address; pass live_period or \
                 title/address, not both."
                    .to_owned(),
            );
        }
        if !LIVE_PERIOD.contains(&period) {
            return Err(
                "Error: live_period must be between 60 and 86400 seconds (24 hours).".to_owned(),
            );
        }
        return Ok(enums::InputMedia::GeoLive(Box::new(
            types::InputMediaGeoLive {
                stopped: false,
                geo_point: point,
                heading: None,
                period: i32::try_from(period).ok(),
                proximity_notification_radius: None,
            },
        )));
    }
    match (title, address) {
        (None, None) => Ok(enums::InputMedia::GeoPoint(Box::new(
            types::InputMediaGeoPoint { geo_point: point },
        ))),
        (None, Some(_)) => Err("Error: A venue needs a title as well as an address.".to_owned()),
        (Some(title), address) => Ok(enums::InputMedia::Venue(Box::new(types::InputMediaVenue {
            geo_point: point,
            title: title.to_owned(),
            address: address.unwrap_or_default().to_owned(),
            provider: String::new(),
            venue_id: String::new(),
            venue_type: String::new(),
        }))),
    }
}

async fn send_location(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), false, |acc| async move {
        const TOOL: &str = "send_location";
        let latitude: f64 = args.get("latitude")?;
        let longitude: f64 = args.get("longitude")?;
        let title: Option<String> = args.get("title")?;
        let address: Option<String> = args.get("address")?;
        let live_period: Option<i64> = args.get("live_period")?;
        let silent: bool = args.get("silent")?;
        let media = match location_media(
            latitude,
            longitude,
            title.as_deref(),
            address.as_deref(),
            live_period,
        ) {
            Ok(m) => m,
            Err(reply) => return Ok(reply),
        };
        let topic = match opt_topic_arg(args) {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        let what = match &media {
            enums::InputMedia::Venue(_) => "Venue",
            enums::InputMedia::GeoLive(_) => "Live location",
            _ => "Location",
        };
        send_one(app, &acc, args, TOOL, media, topic, silent, |target, _| {
            format!("{what} sent to chat {target}.")
        })
        .await
    })
    .await
}

/// The dice emoji Telegram animates.
const DICE: [&str; 6] = ["🎲", "🎯", "🏀", "⚽", "🎳", "🎰"];

/// The value a sent dice landed on, from the answer.
fn dice_value(updates: &enums::Updates) -> Option<i32> {
    let dice = |m: &enums::MessageMedia| match m {
        enums::MessageMedia::Dice(d) => Some(d.value),
        _ => None,
    };
    let list: &[enums::Update] = match updates {
        enums::Updates::UpdateShortSentMessage(s) => return s.media.as_ref().and_then(dice),
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        _ => return None,
    };
    list.iter().find_map(|u| {
        let m = match u {
            enums::Update::NewMessage(u) => &u.message,
            enums::Update::NewChannelMessage(u) => &u.message,
            _ => return None,
        };
        match m {
            enums::Message::Message(m) => m.media.as_ref().and_then(dice),
            _ => None,
        }
    })
}

async fn send_dice(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), false, |acc| async move {
        const TOOL: &str = "send_dice";
        let emoji: String = args.get("emoji")?;
        let silent: bool = args.get("silent")?;
        if !DICE.contains(&emoji.as_str()) {
            return Ok(format!("Error: emoji must be one of {}.", DICE.join(" ")));
        }
        let topic = match opt_topic_arg(args) {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        let media = enums::InputMedia::Dice(Box::new(types::InputMediaDice {
            emoticon: emoji.clone(),
        }));
        send_one(
            app,
            &acc,
            args,
            TOOL,
            media,
            topic,
            silent,
            |target, updates| match dice_value(updates) {
                Some(v) => format!("Dice {emoji} sent to chat {target}. Value: {v}."),
                None => format!("Dice {emoji} sent to chat {target}."),
            },
        )
        .await
    })
    .await
}

/// Sends one media message to `chat_id` after the write checks; `done` words the success.
#[allow(clippy::too_many_arguments)]
async fn send_one(
    app: &App,
    acc: &crate::runtime::Account,
    args: &Args,
    tool: &str,
    media: enums::InputMedia,
    topic: Option<i32>,
    silent: bool,
    done: impl Fn(&dyn std::fmt::Display, &enums::Updates) -> String,
) -> Result<String, ToolError> {
    let (target, entity) = match open_chat(app, acc, tool, args, PolicyAction::Write).await {
        Ok(v) => v,
        Err(reply) => return Ok(reply),
    };
    let peer = match input_of(&entity) {
        Ok(p) => p,
        Err(e) => return Ok(error_reply(tool, &e)),
    };
    let req = media_request(peer, media, topic, silent);
    Ok(match acc.client.invoke(&req).await {
        Ok(updates) => {
            acc.client.feed_own_updates(&updates);
            append_first_sent_message_id(&done(&target, &updates), &updates)
        }
        Err(e) => error_reply(tool, &ResolveError::Rpc(e)),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn locations() {
        let m = location_media(51.5, -0.12, None, None, None).unwrap();
        let enums::InputMedia::GeoPoint(p) = m else {
            panic!("not a point");
        };
        assert_eq!(
            p.geo_point,
            enums::InputGeoPoint::InputGeoPoint(Box::new(types::InputGeoPoint {
                lat: 51.5,
                long: -0.12,
                accuracy_radius: None,
            }))
        );
        let m = location_media(1.0, 2.0, Some(" Cafe "), Some("Main St 1"), None).unwrap();
        let enums::InputMedia::Venue(v) = m else {
            panic!("not a venue");
        };
        assert_eq!(
            (v.title.as_str(), v.address.as_str()),
            ("Cafe", "Main St 1")
        );
        let m = location_media(1.0, 2.0, Some("Cafe"), None, None).unwrap();
        assert!(matches!(m, enums::InputMedia::Venue(v) if v.address.is_empty()));
        let m = location_media(1.0, 2.0, None, None, Some(900)).unwrap();
        let enums::InputMedia::GeoLive(l) = m else {
            panic!("not live");
        };
        assert_eq!(l.period, Some(900));
        assert!(!l.stopped);
        assert!(location_media(91.0, 0.0, None, None, None).is_err());
        assert!(location_media(0.0, -181.0, None, None, None).is_err());
        assert!(location_media(f64::NAN, 0.0, None, None, None).is_err());
        assert!(location_media(0.0, 0.0, None, Some("x"), None).is_err());
        assert!(location_media(0.0, 0.0, Some("x"), None, Some(900)).is_err());
        assert!(location_media(0.0, 0.0, None, None, Some(59)).is_err());
        assert!(location_media(0.0, 0.0, None, None, Some(86_401)).is_err());
    }

    #[test]
    fn media_requests() {
        let dice = enums::InputMedia::Dice(Box::new(types::InputMediaDice {
            emoticon: "🎯".into(),
        }));
        let req = media_request(enums::InputPeer::InputPeerSelf, dice.clone(), Some(4), true);
        assert!(req.silent);
        assert_eq!(req.media, dice);
        assert_eq!(req.reply_to, Some(reply_to_message(4)));
        assert!(req.message.is_empty() && req.random_id >= 0);
        let req = media_request(enums::InputPeer::InputPeerSelf, dice, None, false);
        assert_eq!(req.reply_to, None);
    }

    #[test]
    fn dice_values() {
        let short =
            enums::Updates::UpdateShortSentMessage(Box::new(types::UpdateShortSentMessage {
                out: true,
                id: 3,
                pts: 1,
                pts_count: 1,
                date: 0,
                media: Some(enums::MessageMedia::Dice(Box::new(
                    types::MessageMediaDice {
                        value: 5,
                        emoticon: "🎲".into(),
                        game_outcome: None,
                    },
                ))),
                entities: None,
                ttl_period: None,
            }));
        assert_eq!(dice_value(&short), Some(5));
        assert_eq!(message_ids_in(&short), vec![3]);
        assert_eq!(dice_value(&enums::Updates::TooLong), None);
        assert_eq!(message_ids_in(&enums::Updates::TooLong), Vec::<i32>::new());
        assert_eq!(DICE.len(), 6);
    }

    #[test]
    fn reschedule() {
        let req = reschedule_request(enums::InputPeer::InputPeerSelf, 9, 1_900_000_000, None);
        assert_eq!((req.id, req.schedule_date), (9, Some(1_900_000_000)));
        assert!(req.message.is_none() && req.entities.is_none());
        let req = reschedule_request(
            enums::InputPeer::InputPeerSelf,
            9,
            1_900_000_000,
            Some(("hi".into(), Vec::new())),
        );
        assert_eq!(req.message.as_deref(), Some("hi"));
        assert_eq!(req.entities, Some(Vec::new()));
        assert!(matches!(
            reschedule_mode(None),
            Ok(Some(ParseMode::Markdown))
        ));
        assert!(matches!(reschedule_mode(Some("plain")), Ok(None)));
        assert!(matches!(reschedule_mode(Some("html")), Ok(Some(_))));
        assert!(reschedule_mode(Some("rich")).is_err());
        assert!(reschedule_mode(Some("bogus")).is_err());
        assert_eq!(id_list(&[1, 2]), "[1, 2]");
    }
}
