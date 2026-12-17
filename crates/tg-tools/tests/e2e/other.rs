//! Accounts, events, statistics, communities, custom emoji, people and transcription.

use serde_json::{Value, json};
use tg_client::testkit::Reply;

use crate::harness::*;

fn parse(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_accounts_shows_the_profile_of_each_account() {
    let h = Harness::new().await;
    let out = h.call("list_accounts", json!({})).await;
    assert_eq!(out.ok(), "main: Me (+15550000000) — unknown");
    assert_eq!(
        h.sent_once("users.getUsers"),
        json!({"_": "users.getUsers", "id": [{"_": "inputUserSelf"}]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_accounts_reports_a_failed_profile_lookup() {
    let h = Harness::new().await;
    h.tg.fail("users.getUsers", 400, "USER_INVALID");
    let out = h.call("list_accounts", json!({})).await;
    assert_eq!(out.ok(), "main: (unable to fetch profile)");
}

fn club() -> Value {
    json!({"_": "community", "creator": true, "id": 400, "access_hash": 4000,
        "title": "Club", "date": 5})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn communities_are_listed_with_their_chats() {
    let h = Harness::new().await;
    h.tg.on(
        "communities.getJoinedCommunities",
        &json!({"_": "messages.chats", "chats": [club()]}),
    );
    h.tg.on(
        "communities.getParticipantJoinedChats",
        &json!({"_": "communities.participantJoinedChats", "creator_chat_ids": [SUPERGROUP],
            "joined_chat_ids": [CHANNEL], "chats": world_chats(), "users": []}),
    );
    let out = parse(h.call("list_communities", json!({})).await.ok());
    assert_eq!(out["count"], 1);
    assert_eq!(out["communities"][0]["id"], 400);
    assert_eq!(out["communities"][0]["title"], "Club");
    assert_eq!(out["communities"][0]["creator"], true);

    let out = parse(
        h.call("get_community_chats", json!({"community": "Club"}))
            .await
            .ok(),
    );
    let community = h.sent_once("communities.getParticipantJoinedChats");
    assert_eq!(
        community["community"],
        json!({"_": "inputChannel", "channel_id": 400, "access_hash": 4000})
    );
    assert_eq!(community["participant"], json!({"_": "inputPeerSelf"}));
    let roles: Vec<(i64, &str)> = out["chats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["id"].as_i64().unwrap(),
                c["role_in_community"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        roles,
        [
            (-GROUP, "unknown"),
            (marked_channel(SUPERGROUP), "creator"),
            (marked_channel(CHANNEL), "member"),
        ]
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn an_unknown_community_is_an_error() {
    let h = Harness::new().await;
    h.tg.on(
        "communities.getJoinedCommunities",
        &json!({"_": "messages.chats", "chats": [club()]}),
    );
    let out = h
        .call("get_community_chats", json!({"community": "Nope"}))
        .await;
    assert!(out.err().contains("No joined community matches 'Nope'"));
    assert!(
        h.sent("communities.getParticipantJoinedChats").is_empty(),
        "{:?}",
        h.names()
    );
}

fn full_channel(can_view_stats: bool) -> Value {
    json!({"_": "messages.chatFull", "full_chat": {"_": "channelFull",
        "can_view_stats": can_view_stats, "stats_dc": 2, "id": CHANNEL, "about": "a"},
        "chats": world_chats(), "users": []})
}

fn graph_error() -> Value {
    json!({"_": "statsGraphError", "error": "not enough data"})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn channel_stats_ask_for_broadcast_stats() {
    let h = Harness::new().await;
    h.tg.on("channels.getFullChannel", &full_channel(true));
    h.tg.on(
        "stats.getBroadcastStats",
        &json!({"_": "stats.broadcastStats",
            "period": {"_": "statsDateRangeDays", "min_date": 1_700_000_000, "max_date": 1_700_600_000},
            "followers": {"_": "statsAbsValueAndPrev", "current": 120.0, "previous": 100.0},
            "growth_graph": graph_error(), "followers_graph": graph_error(),
            "mute_graph": graph_error(), "top_hours_graph": graph_error(),
            "interactions_graph": graph_error(), "iv_interactions_graph": graph_error(),
            "views_by_source_graph": graph_error(), "new_followers_by_source_graph": graph_error(),
            "languages_graph": graph_error(), "reactions_by_emotion_graph": graph_error(),
            "story_interactions_graph": graph_error(), "story_reactions_by_emotion_graph": graph_error()}),
    );
    let out = h
        .call(
            "get_channel_stats",
            json!({"chat_id": marked_channel(CHANNEL), "graphs": []}),
        )
        .await;
    let text = out.ok();
    assert!(text.contains("120"), "{text}");
    assert_eq!(
        h.sent_once("stats.getBroadcastStats")["channel"],
        input_channel(CHANNEL)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn channel_stats_are_refused_without_the_right() {
    let h = Harness::new().await;
    h.tg.on("channels.getFullChannel", &full_channel(false));
    let out = h
        .call(
            "get_channel_stats",
            json!({"chat_id": marked_channel(CHANNEL)}),
        )
        .await;
    assert!(out.is_error, "{}", out.text);
    assert!(
        h.sent("stats.getBroadcastStats").is_empty(),
        "{:?}",
        h.names()
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn message_stats_name_the_message() {
    let h = Harness::new().await;
    h.tg.on("channels.getFullChannel", &full_channel(true));
    h.tg.on(
        "stats.getMessageStats",
        &json!({"_": "stats.messageStats", "views_graph": graph_error(),
            "reactions_by_emotion_graph": graph_error()}),
    );
    let out = parse(
        h.call(
            "get_message_stats",
            json!({"chat_id": marked_channel(CHANNEL), "message_id": 5}),
        )
        .await
        .ok(),
    );
    assert_eq!(out["message_id"], 5);
    assert_eq!(
        h.sent_once("stats.getMessageStats"),
        json!({"_": "stats.getMessageStats", "channel": input_channel(CHANNEL), "msg_id": 5})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn messages_after_a_checkpoint_come_oldest_first() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getHistory",
        &messages_json(vec![
            message_json(5, &peer_user(ALICE), "five"),
            message_json(4, &peer_user(ALICE), "four"),
        ]),
    );
    let out = parse(
        h.call(
            "get_messages_after",
            json!({"chat_id": ALICE, "after_id": 3}),
        )
        .await
        .ok(),
    );
    let texts: Vec<&str> = out["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["four", "five"]);
    assert_eq!(out["has_more"], false);
    let req = h.sent_once("messages.getHistory");
    assert_eq!(req["peer"], input_peer(ALICE));
    assert_eq!(req["offset_id"], 4);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn the_incoming_feed_reports_its_state() {
    let h = Harness::new().await;
    let out = parse(h.call("incoming_feed_status", json!({})).await.ok());
    assert_eq!(out["enabled"], false);
    let feed = out["feed_file"].as_str().unwrap();
    assert!(
        feed.starts_with(std::env::var("XDG_STATE_HOME").unwrap().as_str()),
        "{feed}"
    );
    let out = h.call("disable_incoming_feed", json!({})).await;
    assert_eq!(out.ok(), "Incoming feed is not enabled.");
    h.assert_nothing_sent();
}

fn cats() -> Value {
    json!({"_": "stickerSet", "emojis": true, "id": 77, "access_hash": 7, "title": "Cats",
        "short_name": "cats", "count": 1})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn custom_emoji_packs_and_their_emoji() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getEmojiStickers",
        &json!({"_": "messages.allStickers", "hash": 1, "sets": [cats()]}),
    );
    h.tg.on(
        "messages.getStickerSet",
        &json!({"_": "messages.stickerSet", "set": cats(),
            "documents": [{"_": "document", "id": 9, "access_hash": 1, "file_reference": "",
                "date": 1, "mime_type": "application/x-tgsticker", "size": 10, "dc_id": 2,
                "attributes": [{"_": "documentAttributeCustomEmoji", "alt": "😺",
                    "stickerset": {"_": "inputStickerSetID", "id": 77, "access_hash": 7}}]}]}),
    );
    let packs = parse(h.call("get_custom_emoji_packs", json!({})).await.ok());
    assert_eq!(packs[0]["short_name"], "cats");
    assert_eq!(packs[0]["url"], "https://t.me/addemoji/cats");
    let pack = parse(
        h.call("get_custom_emoji_pack", json!({"pack": "cats"}))
            .await
            .ok(),
    );
    assert_eq!(pack["emojis"][0]["document_id"], "9");
    assert_eq!(pack["emojis"][0]["alt"], "😺");
    assert_eq!(
        h.sent_once("messages.getStickerSet")["stickerset"],
        json!({"_": "inputStickerSetShortName", "short_name": "cats"})
    );
}

/// A voice message. Transcripts are cached per message, so each test uses its own id.
fn voice_message(id: i32) -> Value {
    json!({"_": "message", "id": id, "peer_id": peer_user(ALICE), "date": 1_700_000_005,
        "message": "", "from_id": peer_user(ALICE),
        "media": {"_": "messageMediaDocument", "voice": true, "document": {"_": "document",
            "id": 9, "access_hash": 1, "file_reference": "", "date": 1,
            "mime_type": "audio/ogg", "size": 100, "dc_id": 2,
            "attributes": [{"_": "documentAttributeAudio", "voice": true, "duration": 3}]}}})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn telegram_transcription_needs_premium() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![voice_message(6)]),
    );
    let out = h
        .call(
            "transcribe_voice",
            json!({"chat_id": ALICE, "message_id": 6, "engine": "telegram"}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: engine='telegram' transcribes with Telegram's own speech"),
        "{}",
        out.text
    );
    assert!(out.text.contains("needs Telegram Premium"), "{}", out.text);
    assert!(
        h.sent("messages.transcribeAudio").is_empty(),
        "{:?}",
        h.names()
    );
}

/// Answers `users.getUsers` with the world's users, the own one with Premium.
fn premium_me(h: &Harness) {
    h.tg.on_fn("users.getUsers", |req| {
        let users: Vec<Value> = req.params["id"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| {
                u["user_id"].as_i64().map_or_else(
                    || {
                        let mut me = user_json(ME);
                        me["premium"] = json!(true);
                        me
                    },
                    user_json,
                )
            })
            .collect();
        Reply::tl(&Value::Array(users))
    });
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn telegram_transcription_refused_by_telegram_for_premium() {
    let h = Harness::new().await;
    premium_me(&h);
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![voice_message(4)]),
    );
    h.tg.fail("messages.transcribeAudio", 400, "PREMIUM_ACCOUNT_REQUIRED");
    let out = h
        .call(
            "transcribe_voice",
            json!({"chat_id": ALICE, "message_id": 4, "engine": "telegram"}),
        )
        .await;
    assert!(out.err().contains("needs Telegram Premium"), "{}", out.text);
    assert_eq!(h.sent("messages.transcribeAudio").len(), 1);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn telegram_transcription_with_premium() {
    let h = Harness::new().await;
    premium_me(&h);
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![voice_message(5)]),
    );
    h.tg.on(
        "messages.transcribeAudio",
        &json!({"_": "messages.transcribedAudio", "transcription_id": 3, "text": "hello there"}),
    );
    let out = h
        .call(
            "transcribe_voice",
            json!({"chat_id": ALICE, "message_id": 5, "engine": "telegram"}),
        )
        .await;
    assert!(out.ok().contains("hello there"), "{}", out.text);
    assert_eq!(
        h.sent_once("messages.transcribeAudio"),
        json!({"_": "messages.transcribeAudio", "peer": input_peer(ALICE), "msg_id": 5})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn contact_birthdays_top_peers_and_online_contacts() {
    let h = Harness::new().await;
    h.tg.on(
        "contacts.getBirthdays",
        &json!({"_": "contacts.contactBirthdays", "contacts": [{"_": "contactBirthday",
            "contact_id": ALICE, "birthday": {"_": "birthday", "day": 3, "month": 4}}],
            "users": world_users()}),
    );
    h.tg.on(
        "contacts.getTopPeers",
        &json!({"_": "contacts.topPeers", "categories": [{"_": "topPeerCategoryPeers",
            "category": {"_": "topPeerCategoryCorrespondents"}, "count": 1,
            "peers": [{"_": "topPeer", "peer": peer_user(ALICE), "rating": 2.5}]}],
            "chats": [], "users": world_users()}),
    );
    h.tg.on(
        "contacts.getStatuses",
        &json!([{"_": "contactStatus", "user_id": ALICE,
            "status": {"_": "userStatusOnline", "expires": 1_900_000_000}}]),
    );
    h.tg.on(
        "contacts.getContacts",
        &json!({"_": "contacts.contacts", "contacts": [{"_": "contact", "user_id": ALICE,
            "mutual": true}], "saved_count": 0, "users": world_users()}),
    );
    let out = parse(h.call("get_contact_birthdays", json!({})).await.ok());
    assert_eq!(out["birthdays"][0]["user_id"], ALICE);
    assert_eq!(out["birthdays"][0]["birthday"], "--04-03");
    let out = parse(h.call("get_top_peers", json!({})).await.ok());
    assert_eq!(out["people"][0]["id"], ALICE);
    assert_eq!(out["people"][0]["rating"], 2.5);
    let req = h.sent_once("contacts.getTopPeers");
    assert_eq!(
        (&req["correspondents"], &req["groups"], &req["channels"]),
        (&json!(true), &json!(true), &json!(true))
    );
    let out = h.call("get_contacts_online", json!({})).await;
    assert!(out.ok().contains("Alice"), "{}", out.text);
}
