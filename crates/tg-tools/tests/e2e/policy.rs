//! The chat policy: a blocked chat is refused before anything reaches Telegram; refusals are
//! marked as errors.

use serde_json::{Value, json};

use crate::harness::*;

const BLOCKED: &str = "101,-1000000000301";

/// One tool of each module, each naming a blocked chat or user by id.
fn blocked_calls() -> Vec<(&'static str, Value)> {
    let sg = marked_channel(SUPERGROUP);
    vec![
        ("send_message", json!({"chat_id": ALICE, "message": "hi"})),
        ("delete_message", json!({"chat_id": ALICE, "message_id": 1})),
        (
            "forward_messages",
            json!({"from_chat_id": -GROUP, "message_ids": [1], "to_chat_id": ALICE}),
        ),
        ("get_messages", json!({"chat_id": ALICE})),
        ("list_inline_buttons", json!({"chat_id": ALICE})),
        (
            "send_location",
            json!({"chat_id": ALICE, "latitude": 1.0, "longitude": 2.0}),
        ),
        ("get_saved_history", json!({"chat_id": ALICE})),
        (
            "send_reaction",
            json!({"chat_id": ALICE, "message_id": 1, "emoji": "👍"}),
        ),
        ("get_history", json!({"chat_id": sg})),
        ("search_messages", json!({"chat_id": sg, "query": "x"})),
        ("archive_chat", json!({"chat_id": ALICE})),
        ("get_chat", json!({"chat_id": sg})),
        ("pin_chat", json!({"chat_id": ALICE})),
        ("ban_user", json!({"chat_id": sg, "user_id": BOB})),
        ("ban_user", json!({"chat_id": -GROUP, "user_id": ALICE})),
        (
            "invite_to_group",
            json!({"group_id": -GROUP, "user_ids": [ALICE]}),
        ),
        ("get_participants", json!({"chat_id": sg})),
        ("list_invite_links", json!({"chat_id": sg})),
        (
            "add_chat_to_folder",
            json!({"folder_id": 2, "chat_id": ALICE}),
        ),
        ("block_user", json!({"user_id": ALICE})),
        (
            "send_contact",
            json!({"chat_id": ALICE, "phone_number": "+1", "first_name": "A"}),
        ),
        (
            "send_file",
            json!({"chat_id": ALICE, "file_path": "/nonexistent/a.txt"}),
        ),
        ("download_media", json!({"chat_id": ALICE, "message_id": 1})),
        (
            "transcribe_voice",
            json!({"chat_id": ALICE, "message_id": 1}),
        ),
        ("get_stories", json!({"peer": ALICE})),
        ("get_channel_stats", json!({"chat_id": sg})),
        ("get_messages_after", json!({"chat_id": ALICE})),
        ("get_community_chats", json!({"community": sg})),
        ("create_forum_topic", json!({"chat_id": sg, "title": "t"})),
        ("mark_as_read", json!({"chat_id": sg})),
    ]
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn blocked_ids_are_refused_with_nothing_sent() {
    let h = Harness::with_env(&[("TELEGRAM_BLOCKED_CHAT_IDS", BLOCKED)]).await;
    for (tool, args) in blocked_calls() {
        let out = h.call(tool, args.clone()).await;
        assert!(out.is_error, "{tool} {args}: not refused: {}", out.text);
        assert!(
            out.text.contains("restricted by privacy policy"),
            "{tool} {args}: {}",
            out.text
        );
        assert!(
            h.names().is_empty(),
            "{tool} {args}: requests were sent: {:?}",
            h.names()
        );
    }
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn names_that_resolve_to_a_blocked_chat_are_refused_before_acting() {
    let h = Harness::with_env(&[("TELEGRAM_BLOCKED_CHAT_IDS", BLOCKED)]).await;
    let calls = [
        (
            "send_message",
            json!({"chat_id": "@alice", "message": "hi"}),
        ),
        (
            "delete_message",
            json!({"chat_id": "alice", "message_id": 1}),
        ),
        (
            "ban_user",
            json!({"chat_id": "@supergroup", "user_id": BOB}),
        ),
        ("leave_chat", json!({"chat_id": "@supergroup"})),
        ("archive_chat", json!({"chat_id": "@alice"})),
        ("get_history", json!({"chat_id": "@supergroup"})),
    ];
    for (tool, args) in calls {
        let out = h.call(tool, args.clone()).await;
        assert!(out.is_error, "{tool} {args}: not refused: {}", out.text);
        assert!(
            out.text.contains("restricted by privacy policy"),
            "{tool} {args}: {}",
            out.text
        );
        h.assert_no_writes();
    }
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn blocked_usernames_are_refused_with_nothing_sent() {
    let h = Harness::with_env(&[("TELEGRAM_BLOCKED_CHAT_IDS", "@alice")]).await;
    let out = h
        .call(
            "send_message",
            json!({"chat_id": "@alice", "message": "hi"}),
        )
        .await;
    assert!(out.err().contains("restricted by privacy policy"));
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn the_allowlist_refuses_other_chats() {
    let h = Harness::with_env(&[("TELEGRAM_ALLOWED_CHAT_IDS", "102")]).await;
    let out = h
        .call("send_message", json!({"chat_id": ALICE, "message": "hi"}))
        .await;
    assert!(out.is_error, "{}", out.text);
    h.assert_no_writes();
}

/// Refusals across the modules come back marked as errors, and nothing is changed.
#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn refusals_are_marked_as_errors() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![message_json(7, &peer_user(ALICE), "no media here")]),
    );
    let not_voice = files_root().join("not-voice.txt");
    std::fs::write(&not_voice, b"x").unwrap();
    let not_voice = not_voice.to_str().unwrap();
    let sg = marked_channel(SUPERGROUP);
    let cases = [
        (
            "resolve_username",
            json!({"username": "@"}),
            "Error: Invalid username",
        ),
        (
            "edit_forum_topic",
            json!({"chat_id": sg, "topic_id": 1}),
            "Error: Nothing to change",
        ),
        (
            "get_contact_chats",
            json!({"contact_id": -GROUP}),
            "Error: ID -201 is not a user/contact.",
        ),
        (
            "delete_contact_alias",
            json!({"alias": "nobody"}),
            "Error: Alias 'nobody' not found.",
        ),
        (
            "set_contact_alias",
            json!({"alias": " ", "chat_id": "@alice"}),
            "Error: Alias must not be empty.",
        ),
        (
            "get_custom_emoji_pack",
            json!({"pack": ""}),
            "Error: Invalid pack name",
        ),
        (
            "edit_chat_title",
            json!({"chat_id": ALICE, "title": "x"}),
            "Error: Cannot edit title for this entity type",
        ),
        (
            "delete_chat_photo",
            json!({"chat_id": ALICE}),
            "Error: Cannot delete photo for this entity type",
        ),
        (
            "send_voice",
            json!({"chat_id": ALICE, "file_path": not_voice}),
            "File extension is not allowed for send_voice.",
        ),
        (
            "download_media",
            json!({"chat_id": ALICE, "message_id": 7}),
            "Error: No media found in the specified message.",
        ),
        (
            "send_message",
            json!({"chat_id": ALICE, "message": "on 13/09", "parse_mode": "md",
                "custom_emojis": [{"emoji": "👍", "id": 5}]}),
            "Error: custom_emojis needs plain-text messages",
        ),
        (
            "transcribe_voice",
            json!({"chat_id": ALICE, "message_id": 7, "engine": "nope"}),
            "Error: Invalid engine 'nope'",
        ),
        (
            "transcribe_voice",
            json!({"chat_id": ALICE, "message_id": 7, "engine": "groq"}),
            "Error: Message 7 has no voice message or video note to transcribe.",
        ),
    ];
    for (tool, args, start) in cases {
        let out = h.call(tool, args.clone()).await;
        assert!(
            out.is_error && out.text.starts_with(start),
            "{tool} {args}: {}",
            out.text
        );
    }
    // Only lookups and reads went out.
    let reads = [
        "users.getUsers",
        "channels.getChannels",
        "messages.getChats",
        "contacts.resolveUsername",
        "messages.getMessages",
    ];
    let names = h.names();
    assert!(
        names.iter().all(|n| reads.contains(&n.as_str())),
        "{names:?}"
    );
}
