#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap
)]

use tl_api::runtime::{Identifiable, Serializable};

use super::*;
use crate::testkit::{Reply, client};

const CHAT: i64 = 777;

fn msg(id: i32, chat: i64) -> enums::Message {
    let peer = enums::Peer::User(Box::new(types::PeerUser { user_id: chat }));
    let from = None;
    enums::Message::Message(Box::new(types::Message {
        out: false,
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
        from_id: from,
        from_boosts_applied: None,
        from_rank: None,
        peer_id: peer,
        saved_peer_id: None,
        fwd_from: None,
        via_bot_id: None,
        via_business_bot_id: None,
        guestchat_via_from: None,
        reply_to: None,
        date: id,
        message: format!("m{id}"),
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

fn i32_at(b: &[u8], at: usize) -> i32 {
    i32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// Decodes a `messages.getHistory` sent with an `inputPeerUser` (functions have no decoder).
fn parse_history(b: &[u8]) -> functions::messages::GetHistory {
    let at = 4 + 20;
    functions::messages::GetHistory {
        peer: enums::InputPeer::Empty,
        offset_id: i32_at(b, at),
        offset_date: i32_at(b, at + 4),
        add_offset: i32_at(b, at + 8),
        limit: i32_at(b, at + 12),
        max_id: i32_at(b, at + 16),
        min_id: i32_at(b, at + 20),
        hash: 0,
    }
}

/// The ids of a `messages.getMessages` request.
fn parse_get_messages(b: &[u8]) -> Vec<i32> {
    let n = i32_at(b, 8) as usize;
    (0..n).map(|i| i32_at(b, 12 + i * 8 + 4)).collect()
}

/// History of ids 1..=total, answered like Telegram: newest first, below `offset_id`, shifted
/// by `add_offset`.
fn history(total: i32) -> impl Fn(&[u8]) -> Reply + Send + Sync + 'static {
    move |body: &[u8]| {
        let ctor = u32::from_le_bytes(body[..4].try_into().unwrap());
        if ctor == functions::messages::GetHistory::CONSTRUCTOR_ID {
            let r = parse_history(body);
            let ids: Vec<i32> = (1..=total).rev().collect();
            let start = if r.offset_id == 0 {
                0
            } else {
                ids.iter()
                    .position(|&i| i < r.offset_id)
                    .unwrap_or(ids.len())
            };
            let start =
                (start as i64 + i64::from(r.add_offset)).clamp(0, ids.len() as i64) as usize;
            let end = (start + r.limit.max(0) as usize).min(ids.len());
            let messages = ids[start..end].iter().map(|&i| msg(i, CHAT)).collect();
            let answer =
                enums::messages::Messages::Slice(Box::new(types::messages::MessagesSlice {
                    inexact: false,
                    count: total,
                    next_rate: None,
                    offset_id_offset: None,
                    search_flood: None,
                    messages,
                    topics: Vec::new(),
                    chats: Vec::new(),
                    users: Vec::new(),
                }));
            return Reply::Ok(answer.to_bytes());
        }
        if ctor == functions::messages::GetMessages::CONSTRUCTOR_ID {
            let messages = parse_get_messages(body)
                .into_iter()
                .map(|id| match id {
                    5 => msg(5, 999),
                    id if id > total => {
                        enums::Message::Empty(Box::new(types::MessageEmpty { id, peer_id: None }))
                    }
                    id => msg(id, CHAT),
                })
                .collect();
            let answer = enums::messages::Messages::Messages(Box::new(types::messages::Messages {
                messages,
                topics: Vec::new(),
                chats: Vec::new(),
                users: Vec::new(),
            }));
            return Reply::Ok(answer.to_bytes());
        }
        Reply::Err(400, "METHOD_NOT_SCRIPTED")
    }
}

fn requests(log: &crate::testkit::Log) -> Vec<functions::messages::GetHistory> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|b| b[..4] == functions::messages::GetHistory::CONSTRUCTOR_ID.to_le_bytes())
        .map(|b| parse_history(b))
        .collect()
}

fn ids(v: &[Message]) -> Vec<i32> {
    v.iter().map(Message::id).collect()
}

async fn cached_client(
    total: i32,
) -> (
    Client<crate::testkit::Net, SessionStore>,
    crate::testkit::Log,
) {
    let (c, log) = client(history(total)).await;
    c.store()
        .session()
        .put_peer(tg_session::PeerEntry::user(CHAT, 1));
    (c, log)
}

#[tokio::test]
async fn pages_newest_first_with_reference_offsets() {
    let (c, log) = cached_client(250).await;
    let p = IterParams {
        limit: Some(150),
        ..IterParams::default()
    };
    let got = c
        .iter_messages(Some(PeerRef::Id(CHAT)), p)
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(got.len(), 150);
    assert_eq!(got[0].id(), 250);
    assert_eq!(got[149].id(), 101);
    let reqs = requests(&log);
    assert_eq!(reqs.len(), 2);
    assert_eq!((reqs[0].limit, reqs[0].offset_id), (100, 0));
    assert_eq!(
        (reqs[1].limit, reqs[1].offset_id, reqs[1].offset_date),
        (50, 151, 151)
    );
}

#[tokio::test]
async fn min_and_max_id_are_exclusive() {
    let (c, _) = cached_client(50).await;
    let p = IterParams {
        limit: None,
        min_id: 10,
        max_id: 20,
        ..IterParams::default()
    };
    let got = c
        .iter_messages(Some(PeerRef::Id(CHAT)), p)
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(ids(&got), (11..20).rev().collect::<Vec<_>>());
}

#[tokio::test]
async fn reverse_goes_oldest_first() {
    let (c, log) = cached_client(30).await;
    let p = IterParams {
        limit: Some(5),
        min_id: 3,
        reverse: true,
        ..IterParams::default()
    };
    let got = c
        .iter_messages(Some(PeerRef::Id(CHAT)), p)
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(ids(&got), [4, 5, 6, 7, 8]);
    let reqs = requests(&log);
    assert_eq!(
        (reqs[0].offset_id, reqs[0].add_offset, reqs[0].limit),
        (4, -5, 5)
    );
}

#[tokio::test]
async fn limit_zero_only_counts() {
    let (c, log) = cached_client(42).await;
    let p = IterParams {
        limit: Some(0),
        ..IterParams::default()
    };
    let mut it = c.iter_messages(Some(PeerRef::Id(CHAT)), p).await.unwrap();
    assert_eq!(it.total, Some(42));
    assert!(it.next().await.unwrap().is_none());
    assert_eq!(requests(&log).len(), 1);
}

#[tokio::test]
async fn by_id_keeps_order_and_drops_foreign_or_missing() {
    let (c, _) = cached_client(10).await;
    let got = c
        .get_messages_by_id(Some(PeerRef::Id(CHAT)), &[3, 5, 11, 1])
        .await
        .unwrap();
    let got: Vec<Option<i32>> = got.iter().map(|m| m.as_ref().map(Message::id)).collect();
    assert_eq!(got, [Some(3), None, None, Some(1)]);
}

#[tokio::test]
async fn sender_rules_follow_reference() {
    let (c, _) = cached_client(3).await;
    let got = c
        .get_messages_by_id(Some(PeerRef::Id(CHAT)), &[2])
        .await
        .unwrap();
    let m = got[0].as_ref().unwrap();
    // Incoming private message without from_id: the sender is the other user.
    assert_eq!(m.sender_id(), Some(CHAT));
    assert_eq!(m.chat_id(), Some(CHAT));
    assert_eq!(m.text(), "m2");
}
