//! Saved Messages: `list_saved_dialogs`, `get_saved_history` and `list_saved_tags`.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use tg_client::messages::{entity_map, marked_peer_id};
use tg_client::{Entity, Message, ResolveError};
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::{format_tool_result, sanitize_name, sanitize_user_content};
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions};

use super::insights::{input_of, limit_arg, messages_of, open_chat, records_of};
use super::read::target_value;
use super::send::account_is_premium;
use crate::app::{App, account_arg, core_entity, error_reply, with_account};

/// Registers the tools of this file.
pub(super) fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("list_saved_dialogs", list_saved_dialogs)?;
    reg.register("get_saved_history", get_saved_history)?;
    reg.register("list_saved_tags", list_saved_tags)?;
    Ok(())
}

/// `messages.getSavedDialogs` for the first `limit` dialogs.
fn saved_dialogs_request(limit: i32) -> functions::messages::GetSavedDialogs {
    functions::messages::GetSavedDialogs {
        exclude_pinned: false,
        parent_peer: None,
        offset_date: 0,
        offset_id: 0,
        offset_peer: enums::InputPeer::Empty,
        limit,
        hash: 0,
    }
}

/// One saved dialog as the answer describes it.
struct SavedRow {
    peer_id: i64,
    pinned: bool,
    top_message: i32,
}

/// A `messages.SavedDialogs` answer taken apart.
struct SavedAnswer<'a> {
    rows: Vec<SavedRow>,
    /// The last message of each dialog, by id.
    last: HashMap<i32, &'a enums::Message>,
    entities: HashMap<i64, Entity>,
    /// The total number of dialogs, when Telegram sent only a part.
    count: Option<i32>,
}

/// The rows of a `messages.SavedDialogs` answer, with the last messages and the peers.
fn saved_rows(answer: &enums::messages::SavedDialogs) -> SavedAnswer<'_> {
    let (dialogs, messages, users, chats, count) = match answer {
        enums::messages::SavedDialogs::SavedDialogs(a) => {
            (&a.dialogs, &a.messages, &a.users, &a.chats, None)
        }
        enums::messages::SavedDialogs::Slice(a) => {
            (&a.dialogs, &a.messages, &a.users, &a.chats, Some(a.count))
        }
        _ => {
            return SavedAnswer {
                rows: Vec::new(),
                last: HashMap::new(),
                entities: HashMap::new(),
                count: None,
            };
        }
    };
    let rows = dialogs
        .iter()
        .filter_map(|d| match d {
            enums::SavedDialog::SavedDialog(d) => Some(SavedRow {
                peer_id: marked_peer_id(&d.peer)?,
                pinned: d.pinned,
                top_message: d.top_message,
            }),
            enums::SavedDialog::MonoForumDialog(d) => Some(SavedRow {
                peer_id: marked_peer_id(&d.peer)?,
                pinned: false,
                top_message: d.top_message,
            }),
            _ => None,
        })
        .collect();
    let by_id = messages
        .iter()
        .filter_map(|m| match m {
            enums::Message::Message(x) => Some((x.id, m)),
            enums::Message::Service(x) => Some((x.id, m)),
            _ => None,
        })
        .collect();
    SavedAnswer {
        rows,
        last: by_id,
        entities: entity_map(users, chats),
        count,
    }
}

/// The record of one saved dialog.
fn saved_record(row: &SavedRow, entity: Option<&Entity>, last: Option<&enums::Message>) -> Value {
    let name = entity.map_or_else(String::new, tg_client::dialogs::display_name);
    let mut r = Map::new();
    r.insert("chat_id".into(), json!(row.peer_id));
    r.insert(
        "name".into(),
        json!(sanitize_name(if name.is_empty() {
            "[unknown]"
        } else {
            &name
        })),
    );
    r.insert("pinned".into(), json!(row.pinned));
    r.insert("last_message_id".into(), json!(row.top_message));
    if let Some(m) = last {
        let msg = Message::new(m.clone(), &HashMap::new(), None);
        r.insert(
            "last_date".into(),
            json!(isoformat_utc(i64::from(msg.date()))),
        );
        r.insert(
            "last_text".into(),
            json!(sanitize_user_content(Some(msg.text()), 100, true)),
        );
    }
    Value::Object(r)
}

async fn list_saved_dialogs(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "list_saved_dialogs";
        let limit = match limit_arg(args, 50) {
            Ok(l) => l,
            Err(reply) => return Ok(reply),
        };
        let answer = match acc.client.invoke(&saved_dialogs_request(limit)).await {
            Ok(a) => a,
            Err(e) => return Ok(error_reply(TOOL, &ResolveError::Rpc(e))),
        };
        let SavedAnswer {
            rows,
            last,
            entities,
            count,
        } = saved_rows(&answer);
        let policy = &app.policy;
        let records: Vec<Value> = rows
            .iter()
            .filter(|row| {
                let core = entities.get(&row.peer_id).map(core_entity);
                !policy.has_chat_policy()
                    || policy.is_allowed(
                        Some(ChatIdent::Int(row.peer_id)),
                        core.as_ref(),
                        PolicyAction::Read,
                    )
            })
            .map(|row| {
                saved_record(
                    row,
                    entities.get(&row.peer_id),
                    last.get(&row.top_message).copied(),
                )
            })
            .collect();
        let mut meta = Map::new();
        meta.insert(
            "total".into(),
            json!(count.unwrap_or_else(|| i32::try_from(rows.len()).unwrap_or(i32::MAX))),
        );
        Ok(format_tool_result(records, Some(meta)))
    })
    .await
}

/// `messages.getSavedHistory` for the newest `limit` messages saved from `peer`.
fn saved_history_request(
    peer: enums::InputPeer,
    limit: i32,
) -> functions::messages::GetSavedHistory {
    functions::messages::GetSavedHistory {
        parent_peer: None,
        peer,
        offset_id: 0,
        offset_date: 0,
        add_offset: 0,
        limit,
        max_id: 0,
        min_id: 0,
        hash: 0,
    }
}

async fn get_saved_history(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "get_saved_history";
        let limit = match limit_arg(args, 20) {
            Ok(l) => l,
            Err(reply) => return Ok(reply),
        };
        let (target, entity) = match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let result = async {
            let req = saved_history_request(input_of(&entity)?, limit);
            let answer = acc.client.invoke(&req).await?;
            let saved = enums::InputPeer::InputPeerSelf;
            let messages = messages_of(answer, Some(&saved));
            // Saved messages all live in the account's own chat.
            let own_chat = messages.first().and_then(Message::chat_id);
            let records = records_of(&acc, &messages, own_chat, false).await;
            let mut meta = Map::new();
            meta.insert("saved_from".into(), target_value(&target));
            Ok::<_, ResolveError>(format_tool_result(records, Some(meta)))
        }
        .await;
        Ok(result.unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

/// `{"emoji": ...}` or `{"custom_emoji_id": ...}` of a reaction.
fn reaction_value(reaction: &enums::Reaction) -> Value {
    match reaction {
        enums::Reaction::Emoji(e) => {
            json!({"emoji": sanitize_user_content(Some(&e.emoticon), 64, true)})
        }
        enums::Reaction::CustomEmoji(c) => json!({"custom_emoji_id": c.document_id.to_string()}),
        enums::Reaction::Paid => json!({"paid": true}),
        _ => Value::Null,
    }
}

/// The records of a `messages.SavedReactionTags` answer.
fn tag_records(answer: &enums::messages::SavedReactionTags) -> Vec<Value> {
    let tags = match answer {
        enums::messages::SavedReactionTags::SavedReactionTags(t) => &t.tags,
        _ => return Vec::new(),
    };
    tags.iter()
        .filter_map(|t| match t {
            enums::SavedReactionTag::SavedReactionTag(t) => Some(t),
            _ => None,
        })
        .map(|t| {
            let mut r = match reaction_value(&t.reaction) {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            r.insert(
                "title".into(),
                t.title
                    .as_deref()
                    .map_or(Value::Null, |s| json!(sanitize_name(s))),
            );
            r.insert("count".into(), json!(t.count));
            Value::Object(r)
        })
        .collect()
}

/// The reply when an account has no tags.
const NO_TAGS_PREMIUM: &str = "Saved-message tags need Telegram Premium, which this account \
    does not have, so it has no tags.";

async fn list_saved_tags(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        const TOOL: &str = "list_saved_tags";
        let has_chat = args.raw("chat_id").is_some_and(|v| !v.is_null());
        let peer = if has_chat {
            match open_chat(app, &acc, TOOL, args, PolicyAction::Read).await {
                Ok((_, entity)) => match input_of(&entity) {
                    Ok(p) => Some(p),
                    Err(e) => return Ok(error_reply(TOOL, &e)),
                },
                Err(reply) => return Ok(reply),
            }
        } else {
            None
        };
        let result = async {
            let answer = acc
                .client
                .invoke(&functions::messages::GetSavedReactionTags { peer, hash: 0 })
                .await?;
            let records = tag_records(&answer);
            if records.is_empty() && !account_is_premium(&acc).await? {
                return Ok(NO_TAGS_PREMIUM.to_owned());
            }
            Ok::<_, ResolveError>(format_tool_result(records, None))
        }
        .await;
        Ok(result.unwrap_or_else(|e| error_reply(TOOL, &e)))
    })
    .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use tl_api::types;

    use super::*;

    fn message(id: i32, text: &str) -> enums::Message {
        enums::Message::Message(Box::new(types::Message {
            out: true,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: false,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id,
            from_id: None,
            from_boosts_applied: None,
            from_rank: None,
            peer_id: enums::Peer::User(Box::new(types::PeerUser { user_id: 1 })),
            saved_peer_id: Some(enums::Peer::User(Box::new(types::PeerUser { user_id: 5 }))),
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            guestchat_via_from: None,
            reply_to: None,
            date: 1000,
            message: text.into(),
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        }))
    }

    #[test]
    fn requests() {
        let req = saved_dialogs_request(30);
        assert_eq!((req.limit, req.offset_id, req.hash), (30, 0, 0));
        assert!(!req.exclude_pinned && req.parent_peer.is_none());
        let req = saved_history_request(enums::InputPeer::InputPeerSelf, 15);
        assert_eq!(req.peer, enums::InputPeer::InputPeerSelf);
        assert_eq!((req.limit, req.offset_id), (15, 0));
    }

    #[test]
    fn dialogs() {
        let answer =
            enums::messages::SavedDialogs::Slice(Box::new(types::messages::SavedDialogsSlice {
                count: 7,
                dialogs: vec![enums::SavedDialog::SavedDialog(Box::new(
                    types::SavedDialog {
                        pinned: true,
                        peer: enums::Peer::User(Box::new(types::PeerUser { user_id: 5 })),
                        top_message: 11,
                    },
                ))],
                messages: vec![message(11, "hello there")],
                chats: Vec::new(),
                users: Vec::new(),
            }));
        let SavedAnswer {
            rows,
            last,
            entities,
            count,
        } = saved_rows(&answer);
        assert_eq!(count, Some(7));
        assert_eq!(rows.len(), 1);
        let rec = saved_record(&rows[0], entities.get(&5), last.get(&11).copied());
        assert_eq!(
            rec,
            json!({
                "chat_id": 5,
                "name": "[unknown]",
                "pinned": true,
                "last_message_id": 11,
                "last_date": "1970-01-01T00:16:40+00:00",
                "last_text": "hello there",
            })
        );
        let empty = enums::messages::SavedDialogs::NotModified(Box::new(
            types::messages::SavedDialogsNotModified { count: 0 },
        ));
        assert_eq!(saved_rows(&empty).rows.len(), 0);
    }

    #[test]
    fn tags() {
        let answer = enums::messages::SavedReactionTags::SavedReactionTags(Box::new(
            types::messages::SavedReactionTags {
                tags: vec![
                    enums::SavedReactionTag::SavedReactionTag(Box::new(types::SavedReactionTag {
                        reaction: enums::Reaction::Emoji(Box::new(types::ReactionEmoji {
                            emoticon: "\u{1f44d}".into(),
                        })),
                        title: Some("Ideas".into()),
                        count: 3,
                    })),
                    enums::SavedReactionTag::SavedReactionTag(Box::new(types::SavedReactionTag {
                        reaction: enums::Reaction::CustomEmoji(Box::new(
                            types::ReactionCustomEmoji { document_id: 9 },
                        )),
                        title: None,
                        count: 1,
                    })),
                ],
                hash: 0,
            },
        ));
        assert_eq!(
            tag_records(&answer),
            vec![
                json!({"emoji": "\u{1f44d}", "title": "Ideas", "count": 3}),
                json!({"custom_emoji_id": "9", "title": null, "count": 1}),
            ]
        );
        assert_eq!(
            tag_records(&enums::messages::SavedReactionTags::NotModified),
            Vec::<Value>::new()
        );
        assert_eq!(reaction_value(&enums::Reaction::Empty), Value::Null);
    }
}
