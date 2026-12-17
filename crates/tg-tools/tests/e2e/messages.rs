//! Sending, editing, forwarding and deleting messages.

use serde_json::{Value, json};
use tg_client::testkit::Reply;

use crate::harness::*;

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_message_in_a_private_chat() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![message_json(5, &peer_user(ALICE), "hi")]),
    );
    h.tg.on("messages.deleteMessages", &affected());
    let out = h
        .call("delete_message", json!({"chat_id": ALICE, "message_id": 5}))
        .await;
    assert_eq!(out.ok(), "Message 5 deleted.");
    assert_eq!(
        h.sent_once("messages.deleteMessages"),
        json!({"_": "messages.deleteMessages", "revoke": true, "id": [5]})
    );
}

/// Asserts that no `method` request reached Telegram.
#[track_caller]
fn assert_not_sent(h: &Harness, method: &str) {
    assert_eq!(h.sent(method), Vec::<Value>::new(), "{method} was sent");
}

/// Answers a forward with one `updateMessageID` and new message per random id, numbered from
/// `first`, in `dest`.
fn forward_answer(tg: &tg_client::testkit::MockTelegram, dest: Value, first: i32) {
    tg.on_fn("messages.forwardMessages", move |req| {
        let mut updates = Vec::new();
        for (i, r) in req.params["random_id"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            let id = first + i32::try_from(i).unwrap();
            updates.push(json!({"_": "updateMessageID", "id": id, "random_id": r}));
            updates.push(json!({"_": "updateNewMessage",
                "message": message_json(id, &dest, "fwd"), "pts": 20, "pts_count": 1}));
        }
        Reply::tl(&updates_json(updates))
    });
}

fn sent_short(id: i32) -> Value {
    json!({"_": "updateShortSentMessage", "out": true, "id": id, "pts": 11, "pts_count": 1,
        "date": 1_700_000_000})
}

/// A Unix time well in the future (2033-05-18T03:33:20Z).
const LATER: i64 = 2_000_000_000;

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_message_in_a_supergroup_uses_the_channel_method() {
    let h = Harness::new().await;
    h.tg.on("channels.deleteMessages", &affected());
    let out = h
        .call(
            "delete_message",
            json!({"chat_id": marked_channel(SUPERGROUP), "message_id": 7}),
        )
        .await;
    assert_eq!(out.ok(), "Message 7 deleted.");
    assert_eq!(
        h.sent_once("channels.deleteMessages"),
        json!({"_": "channels.deleteMessages", "channel": input_channel(SUPERGROUP), "id": [7]})
    );
    assert_not_sent(&h, "messages.deleteMessages");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_message_refuses_an_id_from_another_chat() {
    let h = Harness::new().await;
    // The message is not in this chat: Telegram answers messageEmpty.
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![json!({"_": "messageEmpty", "id": 9})]),
    );
    let out = h
        .call("delete_message", json!({"chat_id": ALICE, "message_id": 9}))
        .await;
    assert_eq!(
        out.err(),
        format!("Error: Message 9 is not in chat {ALICE}; nothing was deleted.")
    );
    assert_not_sent(&h, "messages.deleteMessages");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_message_reports_telegram_errors() {
    let h = Harness::new().await;
    h.tg.fail("channels.deleteMessages", 403, "MESSAGE_DELETE_FORBIDDEN");
    let out = h
        .call(
            "delete_message",
            json!({"chat_id": marked_channel(SUPERGROUP), "message_id": 7}),
        )
        .await;
    assert!(
        out.err().contains("MESSAGE_DELETE_FORBIDDEN") || out.text.contains("delete"),
        "{}",
        out.text
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_messages_bulk_checks_ids_then_deletes() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![
            message_json(3, &peer_user(ALICE), "a"),
            message_json(4, &peer_user(ALICE), "b"),
        ]),
    );
    h.tg.on(
        "messages.deleteMessages",
        &json!({"_": "messages.affectedMessages", "pts": 10, "pts_count": 2}),
    );
    let out = h
        .call(
            "delete_messages_bulk",
            json!({"chat_id": ALICE, "message_ids": [3, 4]}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Deleted 2 of 2 messages from chat {ALICE}.")
    );
    // revoke defaults to true for the bulk tool.
    assert_eq!(
        h.sent_once("messages.deleteMessages"),
        json!({"_": "messages.deleteMessages", "revoke": true, "id": [3, 4]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_messages_bulk_without_revoke() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![message_json(3, &peer_user(ALICE), "a")]),
    );
    h.tg.on("messages.deleteMessages", &affected());
    let out = h
        .call(
            "delete_messages_bulk",
            json!({"chat_id": ALICE, "message_ids": [3], "revoke": false}),
        )
        .await;
    out.ok();
    assert_eq!(
        h.sent_once("messages.deleteMessages")["revoke"],
        Value::Null
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_messages_bulk_refuses_foreign_ids_and_deletes_nothing() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![
            message_json(3, &peer_user(ALICE), "a"),
            json!({"_": "messageEmpty", "id": 8}),
        ]),
    );
    let out = h
        .call(
            "delete_messages_bulk",
            json!({"chat_id": ALICE, "message_ids": [3, 8]}),
        )
        .await;
    assert_eq!(
        out.err(),
        format!("Error: Message(s) 8 are not in chat {ALICE}; nothing was deleted.")
    );
    assert_not_sent(&h, "messages.deleteMessages");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_messages_bulk_splits_into_batches_of_100() {
    let h = Harness::new().await;
    h.tg.on("channels.deleteMessages", &affected());
    let ids: Vec<i64> = (1..=150).collect();
    let out = h
        .call(
            "delete_messages_bulk",
            json!({"chat_id": marked_channel(SUPERGROUP), "message_ids": ids}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "Deleted 2 of 150 messages from chat {}.",
            marked_channel(SUPERGROUP)
        )
    );
    let sent = h.sent("channels.deleteMessages");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["id"].as_array().unwrap().len(), 100);
    assert_eq!(sent[1]["id"].as_array().unwrap().len(), 50);
    assert_eq!(sent[1]["id"][0], 101);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_messages_bulk_reports_partial_progress() {
    let h = Harness::new().await;
    h.tg.once("channels.deleteMessages", &affected());
    h.tg.fail("channels.deleteMessages", 400, "MESSAGE_ID_INVALID");
    let ids: Vec<i64> = (1..=120).collect();
    let out = h
        .call(
            "delete_messages_bulk",
            json!({"chat_id": marked_channel(SUPERGROUP), "message_ids": ids}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: Cannot delete messages: one or more message IDs are invalid."),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("acknowledged deletion requests for the first 100 of 120 IDs"),
        "{}",
        out.text
    );
    assert_eq!(h.sent("channels.deleteMessages").len(), 2);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_clears_for_me_by_default() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.deleteHistory",
        &json!({"_": "messages.affectedHistory", "pts": 10, "pts_count": 5, "offset": 0}),
    );
    let out = h
        .call("delete_chat_history", json!({"chat_id": ALICE}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Chat {ALICE} history cleared for you: 5 messages deleted.")
    );
    assert_eq!(
        h.sent_once("messages.deleteHistory"),
        json!({"_": "messages.deleteHistory", "peer": input_peer(ALICE), "max_id": 0})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_with_revoke_and_max_id() {
    let h = Harness::new().await;
    h.tg.on("messages.deleteHistory", &affected_history());
    let out = h
        .call(
            "delete_chat_history",
            json!({"chat_id": "@alice", "revoke": true, "max_id": 40}),
        )
        .await;
    assert_eq!(
        out.ok(),
        "Chat @alice history cleared for both parties: 1 messages deleted."
    );
    let req = h.sent_once("messages.deleteHistory");
    assert_eq!(req["revoke"], true);
    assert_eq!(req["max_id"], 40);
    assert_eq!(req["peer"], input_peer(ALICE));
}

fn history_answer(pts_count: i32, offset: i32) -> tg_client::testkit::Reply {
    tg_client::testkit::Reply::tl(&json!({"_": "messages.affectedHistory", "pts": 10,
        "pts_count": pts_count, "offset": offset}))
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_repeats_until_nothing_is_left() {
    let h = Harness::new().await;
    for (count, offset) in [(100, 300), (100, 200), (100, 100), (40, 0)] {
        h.tg.once_fn("messages.deleteHistory", move |_| {
            history_answer(count, offset)
        });
    }
    let out = h
        .call(
            "delete_chat_history",
            json!({"chat_id": ALICE, "max_id": 500}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Chat {ALICE} history cleared for you: 340 messages deleted.")
    );
    let sent = h.sent("messages.deleteHistory");
    assert_eq!(sent.len(), 4);
    assert!(
        sent.iter()
            .all(|r| r["max_id"] == 500 && r["peer"] == input_peer(ALICE))
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_stops_after_a_bounded_number_of_requests() {
    let h = Harness::new().await;
    h.tg.on_fn("messages.deleteHistory", |_| history_answer(1, 50));
    let out = h
        .call("delete_chat_history", json!({"chat_id": ALICE}))
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "Chat {ALICE} history partly cleared for you: 100 messages deleted in 100 \
             requests, then stopped while Telegram still reported more to delete. Call \
             delete_chat_history again to continue."
        )
    );
    assert_eq!(h.sent("messages.deleteHistory").len(), 100);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_failing_midway_says_what_was_deleted() {
    let h = Harness::new().await;
    h.tg.once_fn("messages.deleteHistory", |_| history_answer(100, 20));
    h.tg.fail("messages.deleteHistory", 400, "PEER_ID_INVALID");
    let out = h
        .call("delete_chat_history", json!({"chat_id": ALICE}))
        .await;
    assert!(
        out.err()
            .ends_with(" 100 messages were deleted before the failure."),
        "{}",
        out.text
    );
    assert_eq!(h.sent("messages.deleteHistory").len(), 2);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_in_a_supergroup_for_everyone() {
    let h = Harness::new().await;
    let sg = marked_channel(SUPERGROUP);
    h.tg.on(
        "channels.deleteHistory",
        &updates_json(vec![json!({"_": "updateDeleteChannelMessages",
            "channel_id": SUPERGROUP, "messages": [3, 4, 5], "pts": 9, "pts_count": 3})]),
    );
    let out = h
        .call(
            "delete_chat_history",
            json!({"chat_id": sg, "revoke": true, "max_id": 50}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Chat {sg} history cleared for everyone: 3 messages deleted.")
    );
    let req = h.sent_once("channels.deleteHistory");
    assert_eq!(req["for_everyone"], true);
    assert_eq!(req["channel"], input_channel(SUPERGROUP));
    assert_eq!(req["max_id"], 50);
    assert_not_sent(&h, "messages.deleteHistory");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_in_a_supergroup_for_me() {
    let h = Harness::new().await;
    let sg = marked_channel(SUPERGROUP);
    h.tg.on("channels.deleteHistory", &updates_json(vec![]));
    let out = h.call("delete_chat_history", json!({"chat_id": sg})).await;
    assert_eq!(out.ok(), format!("Chat {sg} history cleared for you."));
    let req = h.sent_once("channels.deleteHistory");
    assert_eq!(req.get("for_everyone"), None);
    assert_eq!(req["max_id"], 0);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_in_a_supergroup_needs_admin_rights_for_everyone() {
    let h = Harness::new().await;
    h.tg.fail("channels.deleteHistory", 400, "CHAT_ADMIN_REQUIRED");
    let out = h
        .call(
            "delete_chat_history",
            json!({"chat_id": marked_channel(SUPERGROUP), "revoke": true}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: Cannot delete chat history: admin privileges are required."
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_in_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on_fn("messages.deleteHistory", |_| history_answer(4, 0));
    let out = h
        .call("delete_chat_history", json!({"chat_id": -GROUP}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Chat -{GROUP} history cleared for you: 4 messages deleted.")
    );
    assert_eq!(
        h.sent_once("messages.deleteHistory")["peer"],
        input_peer(GROUP)
    );
    assert_not_sent(&h, "channels.deleteHistory");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_refuses_a_broadcast_channel() {
    let h = Harness::new().await;
    let out = h
        .call(
            "delete_chat_history",
            json!({"chat_id": marked_channel(CHANNEL), "revoke": true}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: delete_chat_history cannot clear a broadcast channel")
            && out.text.contains("delete_messages_bulk"),
        "{}",
        out.text
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_needs_admin_rights_in_groups() {
    let h = Harness::new().await;
    h.tg.fail("messages.deleteHistory", 400, "CHAT_ADMIN_REQUIRED");
    let out = h
        .call("delete_chat_history", json!({"chat_id": -GROUP}))
        .await;
    assert_eq!(
        out.err(),
        "Error: Cannot delete chat history: admin privileges are required."
    );
    assert_eq!(
        h.sent_once("messages.deleteHistory")["peer"],
        input_peer(GROUP)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_history_reports_other_errors() {
    let h = Harness::new().await;
    h.tg.fail("messages.deleteHistory", 400, "PEER_ID_INVALID");
    let out = h
        .call("delete_chat_history", json!({"chat_id": ALICE}))
        .await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_message_plain_text() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMessage", &sent_short(77));
    let out = h
        .call(
            "send_message",
            json!({"chat_id": ALICE, "message": "hello"}),
        )
        .await;
    assert_eq!(out.ok(), "Message sent successfully. message_id=77");
    let req = h.sent_once("messages.sendMessage");
    assert_eq!(req["peer"], input_peer(ALICE));
    assert_eq!(req["message"], "hello");
    assert!(req["random_id"].is_i64());
    for flag in [
        "silent",
        "noforwards",
        "no_webpage",
        "schedule_date",
        "send_as",
    ] {
        assert_eq!(req[flag], Value::Null, "{flag}");
    }
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_message_with_schedule_protect_silent_and_reply() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMessage", &sent_short(78));
    let out = h
        .call(
            "send_message",
            json!({"chat_id": "@alice", "message": "later", "schedule_date": LATER,
                "protect_content": true, "silent": true, "no_link_preview": true,
                "reply_to": 5}),
        )
        .await;
    assert_eq!(
        out.ok(),
        "Message scheduled for 2033-05-18T03:33:20+00:00. message_id=78"
    );
    let req = h.sent_once("messages.sendMessage");
    assert_eq!(req["schedule_date"], LATER);
    assert_eq!(req["noforwards"], true);
    assert_eq!(req["silent"], true);
    assert_eq!(req["no_webpage"], true);
    assert_eq!(req["reply_to"]["reply_to_msg_id"], 5);
}

/// A date Telegram's 32-bit dates cannot hold (2100-01-01).
const TOO_LATE: i64 = 4_102_444_800;

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn dates_past_2038_are_refused_with_nothing_sent() {
    let h = Harness::new().await;
    let calls = [
        (
            "send_message",
            json!({"chat_id": ALICE, "message": "x", "schedule_date": TOO_LATE}),
        ),
        (
            "send_scheduled_message",
            json!({"chat_id": ALICE, "message": "x", "schedule_date": "2100-01-01T00:00:00Z"}),
        ),
        (
            "forward_messages",
            json!({"from_chat_id": BOB, "message_ids": [1], "to_chat_id": ALICE,
                "schedule_date": TOO_LATE}),
        ),
        (
            "forward_message",
            json!({"from_chat_id": BOB, "message_id": 1, "to_chat_id": ALICE,
                "schedule_date": TOO_LATE}),
        ),
        (
            "reschedule_message",
            json!({"chat_id": ALICE, "message_id": 30, "schedule_date": TOO_LATE}),
        ),
    ];
    let file = files_root().join("late.txt");
    std::fs::write(&file, b"x").unwrap();
    let file = file.to_str().unwrap();
    let calls = calls.into_iter().chain([
        (
            "send_file",
            json!({"chat_id": ALICE, "file_path": file, "schedule_date": TOO_LATE}),
        ),
        (
            "send_album",
            json!({"chat_id": ALICE, "file_paths": [file, file], "schedule_date": TOO_LATE}),
        ),
    ]);
    for (tool, args) in calls {
        let out = h.call(tool, args).await;
        assert!(
            out.is_error
                && out
                    .text
                    .starts_with("Error: schedule_date is too far in the future")
                && out.text.contains("2038-01-19T03:14:07+00:00"),
            "{tool}: {}",
            out.text
        );
        h.assert_no_writes();
    }
    let out = h
        .call(
            "create_poll",
            json!({"chat_id": ALICE, "question": "Q?", "options": ["a", "b"],
                "close_date": "2100-01-01 00:00:00"}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: close_date is too far in the future"),
        "{}",
        out.text
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_message_refuses_a_past_schedule_date() {
    let h = Harness::new().await;
    let out = h
        .call(
            "send_message",
            json!({"chat_id": ALICE, "message": "x", "schedule_date": 1000}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: schedule_date must be in the future"),
        "{}",
        out.text
    );
    assert_not_sent(&h, "messages.sendMessage");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_message_as_a_channel() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMessage", &sent_short(79));
    let out = h
        .call(
            "send_message",
            json!({"chat_id": marked_channel(SUPERGROUP), "message": "hi",
                "send_as": marked_channel(CHANNEL)}),
        )
        .await;
    assert_eq!(out.ok(), "Message sent successfully. message_id=79");
    let req = h.sent_once("messages.sendMessage");
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
    assert_eq!(req["send_as"], input_peer(CHANNEL));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_message_markdown_entities() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMessage", &sent_short(80));
    let out = h
        .call(
            "send_message",
            json!({"chat_id": ALICE, "message": "**bold** text", "parse_mode": "md"}),
        )
        .await;
    out.ok();
    let req = h.sent_once("messages.sendMessage");
    assert_eq!(req["message"], "bold text");
    assert_eq!(
        req["entities"],
        json!([{"_": "messageEntityBold", "offset": 0, "length": 4}])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_message_reports_telegram_errors() {
    let h = Harness::new().await;
    h.tg.fail("messages.sendMessage", 403, "CHAT_WRITE_FORBIDDEN");
    let out = h
        .call(
            "send_message",
            json!({"chat_id": ALICE, "message": "hello"}),
        )
        .await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_message_sends_the_new_text() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.editMessage",
        &updates_json(vec![json!({"_": "updateEditMessage",
            "message": message_json(5, &peer_user(ALICE), "new"), "pts": 11, "pts_count": 1})]),
    );
    let out = h
        .call(
            "edit_message",
            json!({"chat_id": ALICE, "message_id": 5, "new_text": "new"}),
        )
        .await;
    assert_eq!(out.ok(), "Message 5 edited.");
    let req = h.sent_once("messages.editMessage");
    assert_eq!(req["peer"], input_peer(ALICE));
    assert_eq!(req["id"], 5);
    assert_eq!(req["message"], "new");
    assert_eq!(req["no_webpage"], Value::Null);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_message_not_modified() {
    let h = Harness::new().await;
    h.tg.fail("messages.editMessage", 400, "MESSAGE_NOT_MODIFIED");
    let out = h
        .call(
            "edit_message",
            json!({"chat_id": ALICE, "message_id": 5, "new_text": "same", "no_link_preview": true}),
        )
        .await;
    assert_eq!(
        out.text,
        "Message 5 not modified: the new text is the same as the current one."
    );
    assert_eq!(h.sent_once("messages.editMessage")["no_webpage"], true);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_message_reports_other_errors() {
    let h = Harness::new().await;
    h.tg.fail("messages.editMessage", 403, "MESSAGE_AUTHOR_REQUIRED");
    let out = h
        .call(
            "edit_message",
            json!({"chat_id": ALICE, "message_id": 5, "new_text": "x"}),
        )
        .await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn forward_messages_plain() {
    let h = Harness::new().await;
    forward_answer(&h.tg, peer_user(BOB), 500);
    let out = h
        .call(
            "forward_messages",
            json!({"from_chat_id": ALICE, "message_ids": [1, 2], "to_chat_id": BOB}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("2 messages forwarded from {ALICE} to {BOB}.")
    );
    let req = h.sent_once("messages.forwardMessages");
    assert_eq!(req["from_peer"], input_peer(ALICE));
    assert_eq!(req["to_peer"], input_peer(BOB));
    assert_eq!(req["id"], json!([1, 2]));
    assert_eq!(req["random_id"].as_array().unwrap().len(), 2);
    assert_eq!(req["drop_author"], Value::Null);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn forward_messages_with_options() {
    let h = Harness::new().await;
    forward_answer(&h.tg, peer_channel(SUPERGROUP), 900);
    let out = h
        .call(
            "forward_messages",
            json!({"from_chat_id": ALICE, "message_ids": [1, 2],
                "to_chat_id": marked_channel(SUPERGROUP), "silent": true, "drop_captions": true,
                "protect_content": true, "schedule_date": LATER,
                "send_as": marked_channel(CHANNEL)}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "2 messages forwarded from {ALICE} to {}. Destination message IDs: [900, 901].",
            marked_channel(SUPERGROUP)
        )
    );
    let req = h.sent_once("messages.forwardMessages");
    assert_eq!(req["silent"], true);
    assert_eq!(req["drop_author"], true);
    assert_eq!(req["drop_media_captions"], true);
    assert_eq!(req["noforwards"], true);
    assert_eq!(req["schedule_date"], LATER);
    assert_eq!(req["send_as"], input_peer(CHANNEL));
    assert_eq!(req["to_peer"], input_peer(SUPERGROUP));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn forward_messages_needs_ids() {
    let h = Harness::new().await;
    let out = h
        .call(
            "forward_messages",
            json!({"from_chat_id": ALICE, "message_ids": [], "to_chat_id": BOB}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: message_ids must contain at least one id."
    );
    assert_not_sent(&h, "messages.forwardMessages");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn forward_messages_reports_telegram_errors() {
    let h = Harness::new().await;
    h.tg.fail("messages.forwardMessages", 400, "CHAT_FORWARDS_RESTRICTED");
    let out = h
        .call(
            "forward_messages",
            json!({"from_chat_id": ALICE, "message_ids": [1], "to_chat_id": BOB}),
        )
        .await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn forward_message_single() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![message_json(4, &peer_user(ALICE), "a")]),
    );
    forward_answer(&h.tg, peer_user(BOB), 600);
    let out = h
        .call(
            "forward_message",
            json!({"from_chat_id": ALICE, "message_id": 4, "to_chat_id": BOB}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Message 4 forwarded from {ALICE} to {BOB}.")
    );
    let req = h.sent_once("messages.forwardMessages");
    assert_eq!(req["id"], json!([4]));
    assert_eq!(req["from_peer"], input_peer(ALICE));
    assert_eq!(req["to_peer"], input_peer(BOB));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn forward_message_expands_an_album() {
    let h = Harness::new().await;
    let album = |id: i32| {
        let mut m = message_json(id, &peer_user(ALICE), "");
        m["grouped_id"] = json!(77);
        m
    };
    h.tg.once("messages.getMessages", &messages_json(vec![album(4)]));
    h.tg.once(
        "messages.getMessages",
        &messages_json(vec![
            album(3),
            album(4),
            album(5),
            message_json(6, &peer_user(ALICE), "x"),
        ]),
    );
    forward_answer(&h.tg, peer_user(BOB), 600);
    let out = h
        .call(
            "forward_message",
            json!({"from_chat_id": ALICE, "message_id": 4, "to_chat_id": BOB, "silent": true}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "Album of 3 messages forwarded from {ALICE} to {BOB} (auto-expanded from message 4). \
             Destination message IDs: [600, 601, 602]."
        )
    );
    let req = h.sent_once("messages.forwardMessages");
    assert_eq!(req["id"], json!([3, 4, 5]));
    assert_eq!(req["silent"], true);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_scheduled_message_sends_the_ids() {
    let h = Harness::new().await;
    h.tg.on("messages.deleteScheduledMessages", &updates_json(vec![]));
    let out = h
        .call(
            "delete_scheduled_message",
            json!({"chat_id": ALICE, "message_ids": [30, 31]}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Deleted 2 scheduled message(s) from chat {ALICE}.")
    );
    assert_eq!(
        h.sent_once("messages.deleteScheduledMessages"),
        json!({"_": "messages.deleteScheduledMessages", "peer": input_peer(ALICE), "id": [30, 31]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_scheduled_message_needs_ids() {
    let h = Harness::new().await;
    let out = h
        .call(
            "delete_scheduled_message",
            json!({"chat_id": ALICE, "message_ids": []}),
        )
        .await;
    assert_eq!(out.err(), "Error: message_ids must be a non-empty list.");
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn pin_and_unpin_message() {
    let h = Harness::new().await;
    h.tg.on("messages.updatePinnedMessage", &updates_json(vec![]));
    let chat = marked_channel(SUPERGROUP);
    let out = h
        .call(
            "pin_message",
            json!({"chat_id": chat, "message_id": 12, "notify": true}),
        )
        .await;
    assert_eq!(out.ok(), format!("Message 12 pinned in chat {chat}."));
    let out = h
        .call("unpin_message", json!({"chat_id": chat, "message_id": 12}))
        .await;
    assert_eq!(out.ok(), format!("Message 12 unpinned in chat {chat}."));
    let sent = h.sent("messages.updatePinnedMessage");
    assert_eq!(
        sent[0],
        json!({"_": "messages.updatePinnedMessage", "peer": input_peer(SUPERGROUP), "id": 12})
    );
    assert_eq!(sent[1]["unpin"], true);
    assert_eq!(sent[1]["silent"], true);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn pin_message_without_notify_is_silent() {
    let h = Harness::new().await;
    h.tg.fail("messages.updatePinnedMessage", 400, "CHAT_ADMIN_REQUIRED");
    let out = h
        .call("pin_message", json!({"chat_id": -GROUP, "message_id": 3}))
        .await;
    out.err();
    let req = h.sent_once("messages.updatePinnedMessage");
    assert_eq!(req["silent"], true);
    assert_eq!(req["peer"], input_peer(GROUP));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn unpin_all_messages() {
    let h = Harness::new().await;
    h.tg.on("messages.unpinAllMessages", &affected_history());
    let out = h
        .call("unpin_all_messages", json!({"chat_id": ALICE}))
        .await;
    assert_eq!(out.ok(), format!("All messages unpinned in chat {ALICE}."));
    assert_eq!(
        h.sent_once("messages.unpinAllMessages"),
        json!({"_": "messages.unpinAllMessages", "peer": input_peer(ALICE)})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn unpin_all_messages_needs_admin_rights() {
    let h = Harness::new().await;
    h.tg.fail("messages.unpinAllMessages", 400, "CHAT_ADMIN_REQUIRED");
    let out = h
        .call("unpin_all_messages", json!({"chat_id": -GROUP}))
        .await;
    assert_eq!(
        out.err(),
        "Error: Cannot unpin messages: admin privileges are required."
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_typing_shows_and_clears_the_indicator() {
    let h = Harness::new().await;
    h.tg.on("messages.setTyping", &json!(true));
    let out = h
        .call("send_typing", json!({"chat_id": ALICE, "seconds": 0.5}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Typing requests accepted in chat {ALICE} for 0.5s; indicator cleared.")
    );
    let sent = h.sent("messages.setTyping");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["peer"], input_peer(ALICE));
    assert_eq!(sent[0]["action"], json!({"_": "sendMessageTypingAction"}));
    assert_eq!(sent[1]["action"], json!({"_": "sendMessageCancelAction"}));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_typing_checks_the_duration() {
    let h = Harness::new().await;
    let out = h
        .call("send_typing", json!({"chat_id": ALICE, "seconds": 0.1}))
        .await;
    assert!(
        out.err()
            .starts_with("Error: seconds must be between 0.5 and"),
        "{}",
        out.text
    );
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_scheduled_message_parses_markdown_by_default() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMessage", &sent_short(90));
    let out = h
        .call(
            "send_scheduled_message",
            json!({"chat_id": ALICE, "message": "**soon**", "schedule_date": LATER, "silent": true}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Scheduled message 90 for 2033-05-18T03:33:20+00:00 in chat {ALICE}.")
    );
    let req = h.sent_once("messages.sendMessage");
    assert_eq!(req["schedule_date"], LATER);
    assert_eq!(req["message"], "soon");
    assert_eq!(req["silent"], true);
    assert_eq!(req["entities"][0]["_"], "messageEntityBold");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_scheduled_message_refuses_rich_mode_and_past_dates() {
    let h = Harness::new().await;
    let out = h
        .call(
            "send_scheduled_message",
            json!({"chat_id": ALICE, "message": "x", "schedule_date": LATER, "parse_mode": "rich"}),
        )
        .await;
    assert!(
        out.err()
            .contains("is not supported for scheduled messages"),
        "{}",
        out.text
    );
    let out = h
        .call(
            "send_scheduled_message",
            json!({"chat_id": ALICE, "message": "x", "schedule_date": "2001-01-01T00:00:00"}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: schedule_date must be in the future"),
        "{}",
        out.text
    );
    assert_not_sent(&h, "messages.sendMessage");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_scheduled_now_returns_new_ids() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.sendScheduledMessages",
        &updates_json(vec![json!({"_": "updateNewMessage",
            "message": message_json(41, &peer_user(ALICE), "x"), "pts": 12, "pts_count": 1})]),
    );
    let out = h
        .call(
            "send_scheduled_now",
            json!({"chat_id": ALICE, "message_ids": [30]}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Sent 1 scheduled message(s) in chat {ALICE} now. New message IDs: [41].")
    );
    assert_eq!(
        h.sent_once("messages.sendScheduledMessages"),
        json!({"_": "messages.sendScheduledMessages", "peer": input_peer(ALICE), "id": [30]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_scheduled_now_unknown_ids() {
    let h = Harness::new().await;
    h.tg.fail("messages.sendScheduledMessages", 400, "MESSAGE_ID_INVALID");
    let out = h
        .call(
            "send_scheduled_now",
            json!({"chat_id": ALICE, "message_ids": [30, 31]}),
        )
        .await;
    assert_eq!(
        out.err(),
        format!(
            "Error: Not all of [30, 31] are scheduled messages of chat {ALICE}; see \
             get_scheduled_messages. Nothing was sent."
        )
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn reschedule_message_moves_the_date() {
    let h = Harness::new().await;
    h.tg.on("messages.editMessage", &updates_json(vec![]));
    let out = h
        .call(
            "reschedule_message",
            json!({"chat_id": ALICE, "message_id": 30, "schedule_date": LATER}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Scheduled message 30 in chat {ALICE} now goes out at 2033-05-18T03:33:20+00:00.")
    );
    assert_eq!(
        h.sent_once("messages.editMessage"),
        json!({"_": "messages.editMessage", "peer": input_peer(ALICE), "id": 30,
            "schedule_date": LATER})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn reschedule_message_new_text_keeps_the_date() {
    let h = Harness::new().await;
    let mut scheduled = message_json(30, &peer_user(ALICE), "old");
    scheduled["date"] = json!(LATER);
    h.tg.on(
        "messages.getScheduledMessages",
        &messages_json(vec![scheduled]),
    );
    h.tg.on("messages.editMessage", &updates_json(vec![]));
    let out = h
        .call(
            "reschedule_message",
            json!({"chat_id": ALICE, "message_id": 30, "new_text": "new", "parse_mode": "plain"}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "Scheduled message 30 in chat {ALICE} has the new text; it still goes out at \
             2033-05-18T03:33:20+00:00."
        )
    );
    let req = h.sent_once("messages.editMessage");
    assert_eq!(req["message"], "new");
    assert_eq!(req["schedule_date"], LATER);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn reschedule_message_needs_something_to_change() {
    let h = Harness::new().await;
    let out = h
        .call(
            "reschedule_message",
            json!({"chat_id": ALICE, "message_id": 30}),
        )
        .await;
    assert_eq!(out.err(), "Error: Pass schedule_date, new_text or both.");
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_location_point_and_venue() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMedia", &sent_short(95));
    let out = h
        .call(
            "send_location",
            json!({"chat_id": ALICE, "latitude": 51.5, "longitude": -0.12}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Location sent to chat {ALICE}.\nMessageIDs: [95]")
    );
    let out = h
        .call(
            "send_location",
            json!({"chat_id": ALICE, "latitude": 1.0, "longitude": 2.0, "title": "Cafe",
                "address": "Main St 1", "silent": true}),
        )
        .await;
    assert!(out.ok().starts_with("Venue sent"), "{}", out.text);
    let sent = h.sent("messages.sendMedia");
    assert_eq!(sent[0]["peer"], input_peer(ALICE));
    assert_eq!(
        sent[0]["media"],
        json!({"_": "inputMediaGeoPoint",
            "geo_point": {"_": "inputGeoPoint", "lat": 51.5, "long": -0.12}})
    );
    assert_eq!(sent[1]["media"]["_"], "inputMediaVenue");
    assert_eq!(sent[1]["media"]["title"], "Cafe");
    assert_eq!(sent[1]["silent"], true);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_location_rejects_bad_coordinates() {
    let h = Harness::new().await;
    let out = h
        .call(
            "send_location",
            json!({"chat_id": ALICE, "latitude": 91.0, "longitude": 0.0}),
        )
        .await;
    assert_eq!(out.err(), "Error: latitude must be between -90 and 90.");
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_dice_reports_the_value() {
    let h = Harness::new().await;
    let mut short = sent_short(96);
    short["media"] = json!({"_": "messageMediaDice", "value": 4, "emoticon": "🎲"});
    h.tg.on("messages.sendMedia", &short);
    let out = h
        .call("send_dice", json!({"chat_id": ALICE, "emoji": "🎲"}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Dice 🎲 sent to chat {ALICE}. Value: 4.\nMessageIDs: [96]")
    );
    assert_eq!(
        h.sent_once("messages.sendMedia")["media"],
        json!({"_": "inputMediaDice", "emoticon": "🎲"})
    );
    let out = h
        .call("send_dice", json!({"chat_id": ALICE, "emoji": "x"}))
        .await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_default_send_as_in_a_supergroup() {
    let h = Harness::new().await;
    h.tg.on("messages.saveDefaultSendAs", &json!(true));
    let chat = marked_channel(SUPERGROUP);
    let out = h
        .call(
            "set_default_send_as",
            json!({"chat_id": chat, "send_as": marked_channel(CHANNEL)}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "Default sender in chat {chat} set to {}.",
            marked_channel(CHANNEL)
        )
    );
    assert_eq!(
        h.sent_once("messages.saveDefaultSendAs"),
        json!({"_": "messages.saveDefaultSendAs", "peer": input_peer(SUPERGROUP),
            "send_as": input_peer(CHANNEL)})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_default_send_as_refuses_private_chats() {
    let h = Harness::new().await;
    let out = h
        .call(
            "set_default_send_as",
            json!({"chat_id": ALICE, "send_as": "me"}),
        )
        .await;
    assert!(out.err().contains("has no send-as choice"), "{}", out.text);
    assert_not_sent(&h, "messages.saveDefaultSendAs");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_send_as_lists_identities() {
    let h = Harness::new().await;
    h.tg.on(
        "channels.getSendAs",
        &json!({"_": "channels.sendAsPeers", "peers": [
            {"_": "sendAsPeer", "peer": peer_user(ME)},
            {"_": "sendAsPeer", "premium_required": true, "peer": peer_channel(CHANNEL)}],
            "users": world_users(), "chats": world_chats()}),
    );
    let out = h
        .call(
            "get_send_as",
            json!({"chat_id": marked_channel(SUPERGROUP)}),
        )
        .await;
    let text = out.ok();
    assert!(
        text.contains(&marked_channel(CHANNEL).to_string()),
        "{text}"
    );
    assert!(text.contains("Channel"), "{text}");
    assert_eq!(
        h.sent_once("channels.getSendAs")["peer"],
        input_peer(SUPERGROUP)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_send_as_without_identities() {
    let h = Harness::new().await;
    h.tg.fail("channels.getSendAs", 400, "PEER_ID_INVALID");
    let out = h.call("get_send_as", json!({"chat_id": ALICE})).await;
    assert!(out.err().contains("no send-as identities"), "{}", out.text);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mark_as_read_private_and_channel() {
    let h = Harness::new().await;
    h.tg.on("messages.readHistory", &affected());
    h.tg.on("channels.readHistory", &json!(true));
    let out = h.call("mark_as_read", json!({"chat_id": ALICE})).await;
    assert_eq!(
        out.ok(),
        format!("Marked all messages as read in chat {ALICE}.")
    );
    assert_eq!(
        h.sent_once("messages.readHistory"),
        json!({"_": "messages.readHistory", "peer": input_peer(ALICE), "max_id": 0})
    );
    let chat = marked_channel(SUPERGROUP);
    h.call("mark_as_read", json!({"chat_id": chat})).await.ok();
    assert_eq!(
        h.sent_once("channels.readHistory"),
        json!({"_": "channels.readHistory", "channel": input_channel(SUPERGROUP), "max_id": 0})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mark_as_read_respects_the_read_status_list() {
    let h = Harness::with_env(&[("TELEGRAM_READ_STATUS_CHAT_IDS", "-201")]).await;
    let out = h.call("mark_as_read", json!({"chat_id": ALICE})).await;
    assert_eq!(
        out.err(),
        "Read status is restricted by TELEGRAM_READ_STATUS_CHAT_IDS."
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_and_remove_reaction() {
    let h = Harness::new().await;
    h.tg.on("messages.sendReaction", &updates_json(vec![]));
    let out = h
        .call(
            "send_reaction",
            json!({"chat_id": ALICE, "message_id": 5, "emoji": "👍", "big": true}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Reaction '👍' sent to message 5 in chat {ALICE}.")
    );
    let out = h
        .call(
            "remove_reaction",
            json!({"chat_id": ALICE, "message_id": 5}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Reaction removed from message 5 in chat {ALICE}.")
    );
    let sent = h.sent("messages.sendReaction");
    assert_eq!(
        sent[0],
        json!({"_": "messages.sendReaction", "big": true, "peer": input_peer(ALICE), "msg_id": 5,
            "reaction": [{"_": "reactionEmoji", "emoticon": "👍"}]})
    );
    assert_eq!(sent[1]["reaction"], json!([]));
    assert_eq!(sent[1]["big"], Value::Null);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_reaction_custom_emoji_and_errors() {
    let h = Harness::new().await;
    let out = h
        .call(
            "send_reaction",
            json!({"chat_id": ALICE, "message_id": 5, "emoji": "custom:abc"}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: Invalid custom reaction. Use custom:<positive document ID>."
    );
    assert_not_sent(&h, "messages.sendReaction");
    h.tg.fail("messages.sendReaction", 400, "REACTION_INVALID");
    let out = h
        .call(
            "send_reaction",
            json!({"chat_id": ALICE, "message_id": 5, "emoji": "custom:42"}),
        )
        .await;
    out.err();
    assert_eq!(
        h.sent_once("messages.sendReaction")["reaction"],
        json!([{"_": "reactionCustomEmoji", "document_id": 42}])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn save_and_clear_draft() {
    let h = Harness::new().await;
    h.tg.on("messages.saveDraft", &json!(true));
    let out = h
        .call(
            "save_draft",
            json!({"chat_id": ALICE, "message": "<b>hi</b>", "parse_mode": "html",
                "reply_to_msg_id": 5, "no_webpage": true}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Draft saved to chat {ALICE}. Open the chat in Telegram to see and send it.")
    );
    let out = h.call("clear_draft", json!({"chat_id": ALICE})).await;
    assert_eq!(out.ok(), format!("Draft cleared from chat {ALICE}."));
    let sent = h.sent("messages.saveDraft");
    assert_eq!(sent[0]["peer"], input_peer(ALICE));
    assert_eq!(sent[0]["message"], "hi");
    assert_eq!(sent[0]["no_webpage"], true);
    assert_eq!(sent[0]["reply_to"]["reply_to_msg_id"], 5);
    assert_eq!(sent[0]["entities"][0]["_"], "messageEntityBold");
    assert_eq!(
        sent[1],
        json!({"_": "messages.saveDraft", "peer": input_peer(ALICE), "message": ""})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn save_draft_rejects_unknown_parse_mode() {
    let h = Harness::new().await;
    let out = h
        .call(
            "save_draft",
            json!({"chat_id": ALICE, "message": "x", "parse_mode": "rich"}),
        )
        .await;
    assert!(
        out.err().contains("is not supported for drafts"),
        "{}",
        out.text
    );
    assert_not_sent(&h, "messages.saveDraft");
}

fn poll_message(id: i32, multiple: bool, closed: bool) -> Value {
    let mut m = message_json(id, &peer_user(ALICE), "");
    m["media"] = json!({"_": "messageMediaPoll",
        "poll": {"_": "poll", "id": 1, "closed": closed, "multiple_choice": multiple,
            "question": {"_": "textWithEntities", "text": "Q?", "entities": []},
            "answers": [
                {"_": "pollAnswer", "text": {"_": "textWithEntities", "text": "A", "entities": []}, "option": "0"},
                {"_": "pollAnswer", "text": {"_": "textWithEntities", "text": "B", "entities": []}, "option": "1"}],
            "hash": 0},
        "results": {"_": "pollResults"}});
    m
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn vote_poll_sends_the_chosen_option() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![poll_message(8, false, false)]),
    );
    h.tg.on("messages.sendVote", &updates_json(vec![]));
    let out = h
        .call(
            "vote_poll",
            json!({"chat_id": ALICE, "message_id": 8, "option_indices": [1]}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Vote submitted for poll 8 in chat {ALICE}.")
    );
    // option "1" is the byte 0x31.
    assert_eq!(
        h.sent_once("messages.sendVote"),
        json!({"_": "messages.sendVote", "peer": input_peer(ALICE), "msg_id": 8, "options": ["31"]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn vote_poll_refusals() {
    let h = Harness::new().await;
    h.tg.once(
        "messages.getMessages",
        &messages_json(vec![poll_message(8, false, false)]),
    );
    let out = h
        .call(
            "vote_poll",
            json!({"chat_id": ALICE, "message_id": 8, "option_indices": [0, 1]}),
        )
        .await;
    assert_eq!(out.err(), "Error: This poll only allows one answer.");
    h.tg.once(
        "messages.getMessages",
        &messages_json(vec![poll_message(8, false, true)]),
    );
    let out = h
        .call(
            "vote_poll",
            json!({"chat_id": ALICE, "message_id": 8, "option_indices": [0]}),
        )
        .await;
    assert_eq!(out.err(), "Error: Poll is closed.");
    let out = h
        .call(
            "vote_poll",
            json!({"chat_id": ALICE, "message_id": 8, "option_indices": [0, 0]}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: option_indices must not contain duplicates."
    );
    assert_not_sent(&h, "messages.sendVote");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_poll_sends_a_poll() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMedia", &sent_short(120));
    let out = h
        .call(
            "create_poll",
            json!({"chat_id": marked_channel(SUPERGROUP), "question": "Lunch?",
                "options": ["Pizza", "Soup"], "multiple_choice": true}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "Poll created successfully in chat {}.\nMessageIDs: [120]",
            marked_channel(SUPERGROUP)
        )
    );
    let req = h.sent_once("messages.sendMedia");
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
    let poll = &req["media"]["poll"];
    assert_eq!(req["media"]["_"], "inputMediaPoll");
    assert_eq!(poll["question"]["text"], "Lunch?");
    assert_eq!(poll["multiple_choice"], true);
    assert_eq!(poll["public_voters"], true);
    assert_eq!(poll["answers"][1]["text"]["text"], "Soup");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_poll_needs_a_question() {
    let h = Harness::new().await;
    let out = h
        .call(
            "create_poll",
            json!({"chat_id": ALICE, "question": " ", "options": ["a", "b"]}),
        )
        .await;
    assert_eq!(out.err(), "Error: Poll question cannot be empty.");
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn reply_to_message_sends_a_reply() {
    let h = Harness::new().await;
    h.tg.on("messages.sendMessage", &sent_short(130));
    let out = h
        .call(
            "reply_to_message",
            json!({"chat_id": ALICE, "message_id": 5, "text": "sure", "silent": true}),
        )
        .await;
    assert_eq!(out.ok(), format!("Replied to message 5 in chat {ALICE}."));
    let req = h.sent_once("messages.sendMessage");
    assert_eq!(req["message"], "sure");
    assert_eq!(req["silent"], true);
    assert_eq!(
        req["reply_to"],
        json!({"_": "inputReplyToMessage", "reply_to_msg_id": 5})
    );
}

fn dialog_json(read_max: i32, unread: i32, top: i32) -> Value {
    json!({"_": "messages.peerDialogs",
        "dialogs": [{"_": "dialog", "peer": peer_user(ALICE), "top_message": top,
            "read_inbox_max_id": read_max, "unread_count": unread,
            "notify_settings": {"_": "peerNotifySettings"}}],
        "messages": [], "chats": [], "users": world_users(),
        "state": {"_": "updates.state", "pts": 1, "qts": 0, "date": 1, "seq": 0, "unread_count": 0}})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mark_messages_read_verifies_then_reads() {
    let h = Harness::new().await;
    h.tg.once("messages.getPeerDialogs", &dialog_json(10, 2, 12));
    h.tg.once("messages.getPeerDialogs", &dialog_json(10, 2, 12));
    h.tg.once("messages.getPeerDialogs", &dialog_json(12, 0, 12));
    h.tg.once(
        "messages.getHistory",
        &messages_json(vec![
            message_json(12, &peer_user(ALICE), "b"),
            message_json(11, &peer_user(ALICE), "a"),
        ]),
    );
    h.tg.on("messages.getHistory", &messages_json(vec![]));
    h.tg.on("messages.readHistory", &affected());
    let out = h
        .call(
            "mark_messages_read",
            json!({"chat_id": ALICE, "message_ids": [11, 12]}),
        )
        .await;
    let text = out.ok();
    assert!(text.contains("marked_read"), "{text}");
    assert_eq!(
        h.sent_once("messages.readHistory"),
        json!({"_": "messages.readHistory", "peer": input_peer(ALICE), "max_id": 12})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mark_messages_read_refuses_to_read_other_messages() {
    let h = Harness::new().await;
    h.tg.on("messages.getPeerDialogs", &dialog_json(10, 2, 12));
    h.tg.once(
        "messages.getHistory",
        &messages_json(vec![
            message_json(12, &peer_user(ALICE), "b"),
            message_json(11, &peer_user(ALICE), "a"),
        ]),
    );
    h.tg.on("messages.getHistory", &messages_json(vec![]));
    let out = h
        .call(
            "mark_messages_read",
            json!({"chat_id": ALICE, "message_ids": [12]}),
        )
        .await;
    assert!(
        out.err()
            .contains("Unread message 11 would also be marked read. No status changed."),
        "{}",
        out.text
    );
    assert_not_sent(&h, "messages.readHistory");
}

fn two_messages() -> Value {
    messages_json(vec![
        message_json(12, &peer_user(ALICE), "second"),
        message_json(11, &peer_user(ALICE), "first"),
    ])
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_messages_reads_a_page() {
    let h = Harness::new().await;
    h.tg.on("messages.getHistory", &two_messages());
    let out = h.call("get_messages", json!({"chat_id": ALICE})).await;
    let text = out.ok();
    assert!(
        text.starts_with("ID: 12 | Alice Smith (@alice) [id=101]"),
        "{text}"
    );
    assert!(text.contains("Message: first"), "{text}");
    let req = h.sent_once("messages.getHistory");
    assert_eq!(req["peer"], input_peer(ALICE));
    assert_eq!(req["limit"], 20);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_messages_and_get_history() {
    let h = Harness::new().await;
    h.tg.on("messages.getHistory", &two_messages());
    for tool in ["list_messages", "get_history"] {
        let out = h.call(tool, json!({"chat_id": ALICE, "limit": 2})).await;
        let v: Value = serde_json::from_str(out.ok()).unwrap();
        assert_eq!(v["results"][0]["id"], 12, "{tool}");
        assert_eq!(v["results"][1]["text"], "first", "{tool}");
        assert_eq!(v["results"][1]["sender_id"], ALICE, "{tool}");
    }
    for req in h.sent("messages.getHistory") {
        assert_eq!(req["limit"], 2);
        assert_eq!(req["peer"], input_peer(ALICE));
    }
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn search_messages_sends_the_query() {
    let h = Harness::new().await;
    h.tg.on("messages.search", &two_messages());
    let out = h
        .call(
            "search_messages",
            json!({"chat_id": ALICE, "query": "first"}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 2);
    let req = h.sent_once("messages.search");
    assert_eq!(req["q"], "first");
    assert_eq!(req["peer"], input_peer(ALICE));
    assert_eq!(req["filter"], json!({"_": "inputMessagesFilterEmpty"}));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_scheduled_messages_lists_the_queue() {
    let h = Harness::new().await;
    h.tg.on("messages.getScheduledHistory", &two_messages());
    let out = h
        .call("get_scheduled_messages", json!({"chat_id": ALICE}))
        .await;
    assert!(
        out.ok()
            .starts_with(&format!("Scheduled messages in chat {ALICE} (2):")),
        "{}",
        out.text
    );
    assert_eq!(
        h.sent_once("messages.getScheduledHistory"),
        json!({"_": "messages.getScheduledHistory", "peer": input_peer(ALICE), "hash": 0})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_pinned_messages_uses_the_pinned_filter() {
    let h = Harness::new().await;
    h.tg.on("messages.search", &two_messages());
    let out = h
        .call("get_pinned_messages", json!({"chat_id": ALICE}))
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"][0]["text"], "second");
    assert_eq!(
        h.sent_once("messages.search")["filter"],
        json!({"_": "inputMessagesFilterPinned"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_drafts_lists_saved_drafts() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getAllDrafts",
        &updates_json(vec![
            json!({"_": "updateDraftMessage", "peer": peer_user(ALICE),
            "draft": {"_": "draftMessage", "message": "draft text", "date": 1_700_000_000}}),
        ]),
    );
    let out = h.call("get_drafts", json!({})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["count"], 1);
    assert_eq!(v["drafts"][0]["peer_id"], ALICE);
    assert_eq!(v["drafts"][0]["message"], "draft text");
    assert_eq!(h.names(), ["messages.getAllDrafts"]);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_message_context_marks_the_target() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![message_json(11, &peer_user(ALICE), "first")]),
    );
    h.tg.on("messages.getHistory", &messages_json(vec![]));
    let out = h
        .call(
            "get_message_context",
            json!({"chat_id": ALICE, "message_id": 11, "context_size": 1}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["target_message_id"], 11);
    let target: Vec<&Value> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["is_target"] == true)
        .collect();
    assert_eq!(target.len(), 1);
    assert_eq!(target[0]["text"], "first");
    assert_eq!(
        h.sent_once("messages.getMessages")["id"],
        json!([{"_": "inputMessageID", "id": 11}])
    );
}

fn keyboard_message(id: i32) -> Value {
    let mut m = message_json(id, &peer_user(ALICE), "pick one");
    m["reply_markup"] = json!({"_": "replyInlineMarkup", "rows": [
        {"_": "keyboardInlineButtonRow", "buttons": [
            {"_": "keyboardInlineButton", "text": "Yes",
                "type": {"_": "inlineButtonTypeCallback", "data": "y"}},
            {"_": "keyboardInlineButton", "text": "No",
                "type": {"_": "inlineButtonTypeCallback", "data": "n"}}]}]});
    m
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_inline_buttons_of_a_message() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![keyboard_message(11)]),
    );
    let out = h
        .call(
            "list_inline_buttons",
            json!({"chat_id": ALICE, "message_id": 11}),
        )
        .await;
    let text = out.ok();
    assert!(text.contains("\"text\": \"Yes\""), "{text}");
    assert!(text.contains("\"text\": \"No\""), "{text}");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn press_inline_button_sends_the_callback_data() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![keyboard_message(11)]),
    );
    h.tg.on(
        "messages.getBotCallbackAnswer",
        &json!({"_": "messages.botCallbackAnswer", "message": "Thanks", "cache_time": 0}),
    );
    let out = h
        .call(
            "press_inline_button",
            json!({"chat_id": ALICE, "message_id": 11, "button_text": "No"}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["response"], "Thanks");
    assert_eq!(v["alert"], false);
    // "n" is the byte 0x6e.
    assert_eq!(
        h.sent_once("messages.getBotCallbackAnswer"),
        json!({"_": "messages.getBotCallbackAnswer", "peer": input_peer(ALICE), "msg_id": 11,
            "data": "6e"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn press_inline_button_needs_a_choice_and_reports_timeouts() {
    let h = Harness::new().await;
    let out = h
        .call(
            "press_inline_button",
            json!({"chat_id": ALICE, "message_id": 11}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: Provide button_text or button_index to choose a button."
    );
    h.assert_nothing_sent();
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![keyboard_message(11)]),
    );
    h.tg.fail("messages.getBotCallbackAnswer", 400, "BOT_RESPONSE_TIMEOUT");
    let out = h
        .call(
            "press_inline_button",
            json!({"chat_id": ALICE, "message_id": 11, "button_index": 0}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: The bot did not answer the button press in time."),
        "{}",
        out.text
    );
    assert_eq!(h.sent_once("messages.getBotCallbackAnswer")["data"], "79");
}

fn parsed(out: &Outcome) -> Value {
    serde_json::from_str(out.ok()).unwrap_or_else(|e| panic!("{e}: {}", out.text))
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn translate_messages_text() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.translateText",
        &json!({"_": "messages.translateResult",
            "result": [{"_": "textWithEntities", "text": "hallo", "entities": []}]}),
    );
    let out = h
        .call(
            "translate_messages",
            json!({"to_lang": "de", "text": "hello"}),
        )
        .await;
    assert_eq!(parsed(&out), json!({"to_lang": "de", "text": "hallo"}));
    assert_eq!(
        h.sent_once("messages.translateText"),
        json!({"_": "messages.translateText", "to_lang": "de",
            "text": [{"_": "textWithEntities", "text": "hello", "entities": []}]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_unread_mentions_and_reactions() {
    let h = Harness::new().await;
    h.tg.on("messages.getUnreadMentions", &two_messages());
    h.tg.on("messages.getUnreadReactions", &two_messages());
    let chat = marked_channel(SUPERGROUP);
    for (tool, method) in [
        ("get_unread_mentions", "messages.getUnreadMentions"),
        ("get_unread_reactions", "messages.getUnreadReactions"),
    ] {
        let v = parsed(&h.call(tool, json!({"chat_id": chat})).await);
        assert_eq!(v["count"], 2, "{tool}");
        assert_eq!(v["marked_read"], false, "{tool}");
        assert_eq!(v["chat_id"], chat, "{tool}");
        let req = h.sent_once(method);
        assert_eq!(req["peer"], input_peer(SUPERGROUP));
        assert_eq!(req["limit"], 50);
    }
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_poll_results_reads_the_poll() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![poll_message(8, false, false)]),
    );
    h.tg.on("messages.getPollResults", &updates_json(vec![]));
    let v = parsed(
        &h.call(
            "get_poll_results",
            json!({"chat_id": ALICE, "message_id": 8}),
        )
        .await,
    );
    assert_eq!(v["question"], "Q?");
    assert_eq!(v["options"][1]["text"], "B");
    assert_eq!(v["options"][1]["votes"], Value::Null);
    assert!(
        v["results_note"]
            .as_str()
            .unwrap()
            .starts_with("Telegram sent no vote counts"),
        "{v}"
    );
    assert_eq!(
        h.sent_once("messages.getPollResults"),
        json!({"_": "messages.getPollResults", "peer": input_peer(ALICE), "msg_id": 8, "poll_hash": 0})
    );
}

/// Poll results with `a` and `b` votes for the two options of [`poll_message`].
fn poll_counts(a: i32, b: i32) -> Value {
    json!({"_": "pollResults", "total_voters": a + b, "results": [
        {"_": "pollAnswerVoters", "option": "0", "voters": a},
        {"_": "pollAnswerVoters", "option": "1", "voters": b, "chosen": true}]})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_poll_results_uses_the_refreshed_counts() {
    let h = Harness::new().await;
    let mut message = poll_message(8, false, false);
    message["media"]["results"] = poll_counts(1, 1);
    h.tg.on("messages.getMessages", &messages_json(vec![message]));
    h.tg.on(
        "messages.getPollResults",
        &updates_json(vec![json!({"_": "updateMessagePoll", "poll_id": 1,
            "results": poll_counts(3, 4)})]),
    );
    let v = parsed(
        &h.call(
            "get_poll_results",
            json!({"chat_id": ALICE, "message_id": 8}),
        )
        .await,
    );
    assert_eq!(
        (
            v["options"][0]["votes"].clone(),
            v["options"][1]["votes"].clone()
        ),
        (json!(3), json!(4))
    );
    assert_eq!(v["total_voters"], 7);
    assert_eq!(v["options"][1]["chosen"], true);
    assert_eq!(v.get("stale"), None);
    assert_eq!(v.get("results_note"), None);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_poll_results_marks_old_counts_as_stale_when_the_refresh_fails() {
    let h = Harness::new().await;
    let mut message = poll_message(8, false, false);
    message["media"]["results"] = poll_counts(2, 5);
    h.tg.on("messages.getMessages", &messages_json(vec![message]));
    h.tg.fail("messages.getPollResults", 400, "MESSAGE_ID_INVALID");
    let v = parsed(
        &h.call(
            "get_poll_results",
            json!({"chat_id": ALICE, "message_id": 8}),
        )
        .await,
    );
    assert_eq!(v["options"][1]["votes"], 5);
    assert_eq!(v["stale"], true);
    assert_eq!(
        v["results_note"],
        "Telegram did not refresh the counts (MESSAGE_ID_INVALID); these are the counts the \
         message carried when it was last loaded and may be out of date."
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_poll_results_fails_when_there_are_no_counts_to_fall_back_on() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![poll_message(8, false, false)]),
    );
    h.tg.fail("messages.getPollResults", 400, "MESSAGE_ID_INVALID");
    let out = h
        .call(
            "get_poll_results",
            json!({"chat_id": ALICE, "message_id": 8}),
        )
        .await;
    assert!(out.err().contains("MESSAGE_ID_INVALID"), "{}", out.text);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_message_read_time() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getOutboxReadDate",
        &json!({"_": "outboxReadDate", "date": 1_700_000_100}),
    );
    let out = h
        .call(
            "get_message_read_time",
            json!({"chat_id": ALICE, "message_id": 8}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Message 8 in chat {ALICE} was read at 2023-11-14T22:15:00+00:00.")
    );
    assert_eq!(
        h.sent_once("messages.getOutboxReadDate"),
        json!({"_": "messages.getOutboxReadDate", "peer": input_peer(ALICE), "msg_id": 8})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_message_read_time_reports_errors() {
    let h = Harness::new().await;
    h.tg.fail("messages.getOutboxReadDate", 400, "MESSAGE_ID_INVALID");
    let out = h
        .call(
            "get_message_read_time",
            json!({"chat_id": ALICE, "message_id": 8}),
        )
        .await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_media_counts() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getSearchCounters",
        &json!([{"_": "messages.searchCounter",
            "filter": {"_": "inputMessagesFilterPhotos"}, "count": 4}]),
    );
    let v = parsed(&h.call("get_media_counts", json!({"chat_id": ALICE})).await);
    assert_eq!(v["counts"]["photos"], 4);
    let req = h.sent_once("messages.getSearchCounters");
    assert_eq!(req["peer"], input_peer(ALICE));
    assert_eq!(req["filters"][0], json!({"_": "inputMessagesFilterPhotos"}));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_message_views_does_not_count_a_view() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessagesViews",
        &json!({"_": "messages.messageViews",
            "views": [{"_": "messageViews", "views": 42, "forwards": 3}],
            "chats": world_chats(), "users": world_users()}),
    );
    let chat = marked_channel(CHANNEL);
    let v = parsed(
        &h.call(
            "get_message_views",
            json!({"chat_id": chat, "message_ids": [3]}),
        )
        .await,
    );
    assert_eq!(
        v["results"][0],
        json!({"message_id": 3, "views": 42, "forwards": 3, "replies": null})
    );
    let req = h.sent_once("messages.getMessagesViews");
    assert_eq!(req["increment"], false);
    assert_eq!(req["id"], json!([3]));
    assert_eq!(req["peer"], input_peer(CHANNEL));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn saved_messages_tools() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getSavedDialogs",
        &json!({"_": "messages.savedDialogs",
            "dialogs": [{"_": "savedDialog", "peer": peer_user(ALICE), "top_message": 12}],
            "messages": [message_json(12, &peer_user(ME), "saved")],
            "chats": world_chats(), "users": world_users()}),
    );
    h.tg.on("messages.getSavedHistory", &two_messages());
    h.tg.on(
        "messages.getSavedReactionTags",
        &json!({"_": "messages.savedReactionTags", "hash": 0, "tags": [{"_": "savedReactionTag",
            "reaction": {"_": "reactionEmoji", "emoticon": "👍"}, "title": "good", "count": 2}]}),
    );
    let v = parsed(&h.call("list_saved_dialogs", json!({})).await);
    assert_eq!(v["results"][0]["chat_id"], ALICE);
    assert_eq!(v["results"][0]["last_text"], "saved");
    let v = parsed(&h.call("get_saved_history", json!({"chat_id": ALICE})).await);
    assert_eq!(v["saved_from"], ALICE);
    assert_eq!(v["results"][1]["text"], "first");
    let v = parsed(&h.call("list_saved_tags", json!({})).await);
    assert_eq!(
        v["results"],
        json!([{"emoji": "👍", "title": "good", "count": 2}])
    );
    assert_eq!(h.sent_once("messages.getSavedDialogs")["limit"], 50);
    assert_eq!(
        h.sent_once("messages.getSavedHistory")["peer"],
        input_peer(ALICE)
    );
    h.sent_once("messages.getSavedReactionTags");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_calls_searches_phone_calls() {
    let h = Harness::new().await;
    h.tg.on("messages.search", &messages_json(vec![]));
    let out = h.call("list_calls", json!({})).await;
    assert_eq!(out.ok(), "No calls found matching the criteria.");
    let req = h.sent_once("messages.search");
    assert_eq!(req["filter"], json!({"_": "inputMessagesFilterPhoneCalls"}));
    assert_eq!(req["peer"], json!({"_": "inputPeerEmpty"}));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn search_global_across_chats() {
    let h = Harness::new().await;
    h.tg.on("messages.searchGlobal", &two_messages());
    let v = parsed(&h.call("search_global", json!({"query": "x"})).await);
    assert_eq!(v["results"][0]["chat_id"], ALICE);
    assert_eq!(v["exhausted"], true);
    let req = h.sent_once("messages.searchGlobal");
    assert_eq!(req["q"], "x");
    assert_eq!(req["limit"], 20);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_chat_history_writes_the_file() {
    let h = Harness::new().await;
    h.tg.once("messages.getHistory", &two_messages());
    h.tg.on("messages.getHistory", &messages_json(vec![]));
    let path = files_root().join("export-history.jsonl");
    let v = parsed(
        &h.call(
            "export_chat_history",
            json!({"chat_id": ALICE, "output_path": path.to_str().unwrap()}),
        )
        .await,
    );
    assert_eq!(v["status"], "ok");
    assert_eq!(v["messages_exported"], 2);
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("first"), "{written}");
    assert!(written.contains("second"), "{written}");
    assert_eq!(h.sent("messages.getHistory")[0]["peer"], input_peer(ALICE));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_unread_messages_writes_the_unread_part() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogs",
        &json!({"_": "messages.dialogs",
            "dialogs": [{"_": "dialog", "peer": peer_user(ALICE), "top_message": 12,
                "read_inbox_max_id": 10, "unread_count": 2,
                "notify_settings": {"_": "peerNotifySettings"}}],
            "messages": [message_json(12, &peer_user(ALICE), "b")],
            "chats": [], "users": world_users()}),
    );
    h.tg.on(
        "messages.getHistory",
        &messages_json(vec![
            message_json(12, &peer_user(ALICE), "second unread"),
            message_json(11, &peer_user(ALICE), "first unread"),
        ]),
    );
    let path = files_root().join("unread.json");
    let v = parsed(
        &h.call(
            "export_unread_messages",
            json!({"chat_ids": [ALICE], "output_path": path.to_str().unwrap()}),
        )
        .await,
    );
    assert_eq!(v["status"], "ok");
    assert_eq!(v["chats_processed"], 1);
    assert_eq!(v["messages_exported"], 2);
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let chat = &written["chats"][ALICE.to_string()];
    assert_eq!(chat["unread_count_at_export"], 2);
    assert_eq!(chat["messages_exported"], 2);
    let history = h.sent_once("messages.getHistory");
    assert_eq!(history["peer"], input_peer(ALICE));
    assert_eq!(history["limit"], 2);
    // Nothing is marked as read.
    assert_not_sent(&h, "messages.readHistory");
    // A second run resumes: the chat is already in the file.
    let v = parsed(
        &h.call(
            "export_unread_messages",
            json!({"chat_ids": [ALICE], "output_path": path.to_str().unwrap()}),
        )
        .await,
    );
    assert_eq!(
        (v["chats_processed"].clone(), v["chats_skipped"].clone()),
        (json!(0), json!(1))
    );
    assert_eq!(h.sent("messages.getHistory").len(), 1);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_chat_history_refuses_paths_outside_the_roots() {
    let h = Harness::new().await;
    let out = h
        .call(
            "export_chat_history",
            json!({"chat_id": ALICE, "output_path": "/etc/telegram-export.jsonl"}),
        )
        .await;
    out.err();
    assert_not_sent(&h, "messages.getHistory");
}
