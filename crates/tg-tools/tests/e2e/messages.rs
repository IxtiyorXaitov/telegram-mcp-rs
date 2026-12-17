//! Sending, editing, forwarding and deleting messages.

use serde_json::json;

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
