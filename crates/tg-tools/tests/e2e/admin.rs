//! Groups, channels and chats: membership, admin rights, invites, folders and settings.

use serde_json::{Value, json};

use crate::harness::*;

const SG: i64 = -1_000_000_000_301;
const CH: i64 = -1_000_000_000_302;
const GRP: i64 = -201;

fn empty_updates() -> Value {
    updates_json(vec![])
}

/// The names of the rights set to true in a decoded rights object.
fn rights_on(v: &Value) -> Vec<String> {
    let mut on: Vec<String> = v
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, x)| **x == json!(true))
        .map(|(k, _)| k.clone())
        .collect();
    on.sort();
    on
}

// --- ban_user / unban_user ---------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn ban_user_in_a_supergroup() {
    let h = Harness::new().await;
    h.tg.on("channels.editBanned", &empty_updates());
    let out = h
        .call("ban_user", json!({"chat_id": SG, "user_id": BOB}))
        .await;
    assert_eq!(
        out.ok(),
        format!("User {BOB} banned from chat Supergroup (ID: {SG}).")
    );
    let req = h.sent_once("channels.editBanned");
    assert_eq!(req["channel"], input_channel(SUPERGROUP));
    assert_eq!(req["participant"], input_peer(BOB));
    assert_eq!(req["banned_rights"]["until_date"], 0);
    assert_eq!(
        rights_on(&req["banned_rights"]),
        [
            "change_info",
            "embed_links",
            "invite_users",
            "pin_messages",
            "send_games",
            "send_gifs",
            "send_inline",
            "send_media",
            "send_messages",
            "send_polls",
            "send_stickers",
            "view_messages"
        ]
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn ban_user_refuses_a_basic_group_without_a_request() {
    let h = Harness::new().await;
    let out = h
        .call("ban_user", json!({"chat_id": GRP, "user_id": BOB}))
        .await;
    assert!(
        out.err().contains("basic group, which has no ban list"),
        "{}",
        out.text
    );
    assert_eq!(h.sent("channels.editBanned"), Vec::<Value>::new());
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn ban_user_reports_missing_admin_rights() {
    let h = Harness::new().await;
    h.tg.fail("channels.editBanned", 400, "CHAT_ADMIN_REQUIRED");
    let out = h
        .call("ban_user", json!({"chat_id": SG, "user_id": BOB}))
        .await;
    assert!(
        out.err().contains("CHAT_ADMIN_REQUIRED") || out.text.contains("admin"),
        "{}",
        out.text
    );
    assert_eq!(h.sent("channels.editBanned").len(), 1);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn unban_user_clears_every_restriction() {
    let h = Harness::new().await;
    h.tg.on("channels.editBanned", &empty_updates());
    let out = h
        .call("unban_user", json!({"chat_id": SG, "user_id": BOB}))
        .await;
    assert_eq!(
        out.ok(),
        format!("User {BOB} unbanned from chat Supergroup (ID: {SG}).")
    );
    let req = h.sent_once("channels.editBanned");
    assert_eq!(req["participant"], input_peer(BOB));
    assert_eq!(rights_on(&req["banned_rights"]), Vec::<String>::new());
}

// --- remove_user ----------------------------------------------------------------------

fn participant(user: i64) -> Value {
    json!({"_": "channels.channelParticipant",
        "participant": {"_": "channelParticipant", "user_id": user, "date": 1},
        "chats": [], "users": [user_json(user)]})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn remove_user_from_a_supergroup_bans_then_unbans() {
    let h = Harness::new().await;
    h.tg.on("channels.getParticipant", &participant(BOB));
    h.tg.on("channels.editBanned", &empty_updates());
    let out = h
        .call("remove_user", json!({"chat_id": SG, "user_id": BOB}))
        .await;
    assert_eq!(
        out.ok(),
        format!("User {BOB} removed from chat Supergroup (ID: {SG}). No ban left in place.")
    );
    let check = h.sent_once("channels.getParticipant");
    assert_eq!(check["channel"], input_channel(SUPERGROUP));
    assert_eq!(check["participant"], input_peer(BOB));
    let bans = h.sent("channels.editBanned");
    assert_eq!(bans.len(), 2);
    assert_eq!(rights_on(&bans[0]["banned_rights"]), ["view_messages"]);
    assert_eq!(rights_on(&bans[1]["banned_rights"]), Vec::<String>::new());
    assert_eq!(bans[1]["participant"], input_peer(BOB));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn remove_user_refuses_someone_who_already_left() {
    let h = Harness::new().await;
    h.tg.on(
        "channels.getParticipant",
        &json!({"_": "channels.channelParticipant",
            "participant": {"_": "channelParticipantLeft", "peer": peer_user(BOB)},
            "chats": [], "users": [user_json(BOB)]}),
    );
    let out = h
        .call("remove_user", json!({"chat_id": SG, "user_id": BOB}))
        .await;
    assert_eq!(out.err(), "Error: The user is not a member of this chat.");
    assert_eq!(h.sent("channels.editBanned"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn remove_user_keeps_the_ban_warning_when_unban_fails() {
    let h = Harness::new().await;
    h.tg.on("channels.getParticipant", &participant(BOB));
    h.tg.once("channels.editBanned", &empty_updates());
    h.tg.fail("channels.editBanned", 400, "CHAT_ADMIN_REQUIRED");
    let out = h
        .call("remove_user", json!({"chat_id": SG, "user_id": BOB}))
        .await;
    assert!(out.err().contains("currently BANNED"), "{}", out.text);
    assert_eq!(h.sent("channels.editBanned").len(), 2);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn remove_user_from_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("messages.deleteChatUser", &empty_updates());
    let out = h
        .call("remove_user", json!({"chat_id": GRP, "user_id": BOB}))
        .await;
    assert_eq!(
        out.ok(),
        format!("User {BOB} removed from chat Group (ID: {GRP}). No ban left in place.")
    );
    let req = h.sent_once("messages.deleteChatUser");
    assert_eq!(req["chat_id"], GROUP);
    assert_eq!(req["user_id"], input_user(BOB));
    assert!(req.get("revoke_history").is_none());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn remove_user_refuses_the_current_account() {
    let h = Harness::new().await;
    let out = h
        .call("remove_user", json!({"chat_id": SG, "user_id": ME}))
        .await;
    assert!(out.err().contains("Use leave_chat instead"), "{}", out.text);
    h.assert_no_writes();
    assert_eq!(h.sent("channels.getParticipant"), Vec::<Value>::new());
}

// --- leave_chat -----------------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn leave_a_supergroup() {
    let h = Harness::new().await;
    h.tg.on("channels.leaveChannel", &empty_updates());
    let out = h.call("leave_chat", json!({"chat_id": SG})).await;
    assert_eq!(
        out.ok(),
        format!("Left channel/supergroup Supergroup (ID: {SG}).")
    );
    assert_eq!(
        h.sent_once("channels.leaveChannel"),
        json!({"_": "channels.leaveChannel", "channel": input_channel(SUPERGROUP)})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn leave_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("messages.deleteChatUser", &empty_updates());
    let out = h.call("leave_chat", json!({"chat_id": GRP})).await;
    assert_eq!(out.ok(), format!("Left basic group Group (ID: {GRP})."));
    let req = h.sent_once("messages.deleteChatUser");
    assert_eq!(req["chat_id"], GROUP);
    assert_eq!(
        req["user_id"],
        json!({"_": "inputUser", "user_id": ME, "access_hash": 1})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn leave_chat_refuses_a_user() {
    let h = Harness::new().await;
    let out = h.call("leave_chat", json!({"chat_id": ALICE})).await;
    assert!(out.err().contains("not a user"), "{}", out.text);
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn leave_chat_reports_telegram_errors() {
    let h = Harness::new().await;
    h.tg.fail("channels.leaveChannel", 400, "CHANNEL_PRIVATE");
    let out = h.call("leave_chat", json!({"chat_id": CH})).await;
    out.err();
    assert_eq!(h.sent("channels.leaveChannel").len(), 1);
}

// --- promote_admin / demote_admin -----------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn promote_admin_in_a_supergroup_with_default_rights() {
    let h = Harness::new().await;
    h.tg.on("channels.editAdmin", &empty_updates());
    let out = h
        .call("promote_admin", json!({"group_id": SG, "user_id": BOB}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Successfully promoted user {BOB} to admin in Supergroup")
    );
    let req = h.sent_once("channels.editAdmin");
    assert_eq!(req["channel"], input_channel(SUPERGROUP));
    assert_eq!(req["user_id"], input_user(BOB));
    assert_eq!(req["rank"], "Admin");
    let on = rights_on(&req["admin_rights"]);
    assert!(on.contains(&"ban_users".to_owned()), "{on:?}");
    assert!(on.contains(&"delete_messages".to_owned()), "{on:?}");
    assert!(!on.contains(&"add_admins".to_owned()), "{on:?}");
    assert!(!on.contains(&"anonymous".to_owned()), "{on:?}");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn promote_admin_with_chosen_rights() {
    let h = Harness::new().await;
    h.tg.on("channels.editAdmin", &empty_updates());
    let out = h
        .call(
            "promote_admin",
            json!({"group_id": SG, "user_id": BOB,
                "rights": {"ban_users": false, "add_admins": true}}),
        )
        .await;
    out.ok();
    let on = rights_on(&h.sent_once("channels.editAdmin")["admin_rights"]);
    assert!(on.contains(&"add_admins".to_owned()), "{on:?}");
    assert!(!on.contains(&"ban_users".to_owned()), "{on:?}");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn promote_admin_in_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("messages.editChatAdmin", &json!(true));
    let out = h
        .call("promote_admin", json!({"group_id": GRP, "user_id": BOB}))
        .await;
    assert!(out.ok().starts_with(&format!(
        "Successfully promoted user {BOB} to admin in Group"
    )));
    assert_eq!(
        h.sent_once("messages.editChatAdmin"),
        json!({"_": "messages.editChatAdmin", "chat_id": GROUP,
            "user_id": input_user(BOB), "is_admin": true})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn promote_admin_explains_mutual_contacts() {
    let h = Harness::new().await;
    h.tg.fail("channels.editAdmin", 400, "USER_NOT_MUTUAL_CONTACT");
    let out = h
        .call("promote_admin", json!({"group_id": SG, "user_id": BOB}))
        .await;
    assert!(out.err().contains("not mutual contacts"), "{}", out.text);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn demote_admin_in_a_supergroup() {
    let h = Harness::new().await;
    h.tg.on("channels.editAdmin", &empty_updates());
    let out = h
        .call("demote_admin", json!({"group_id": SG, "user_id": BOB}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Successfully demoted user {BOB} from admin in Supergroup")
    );
    let req = h.sent_once("channels.editAdmin");
    assert_eq!(req["user_id"], input_user(BOB));
    assert_eq!(rights_on(&req["admin_rights"]), Vec::<String>::new());
    assert_eq!(req["rank"], "");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn demote_admin_in_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("messages.editChatAdmin", &json!(true));
    let out = h
        .call("demote_admin", json!({"group_id": GRP, "user_id": BOB}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Successfully demoted user {BOB} from admin in Group")
    );
    assert_eq!(h.sent_once("messages.editChatAdmin")["is_admin"], false);
}

// --- report_spam ----------------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn report_spam_for_a_chat() {
    let h = Harness::new().await;
    h.tg.on("messages.reportSpam", &json!(true));
    let out = h.call("report_spam", json!({"chat_id": BOB})).await;
    assert_eq!(out.ok(), format!("Chat {BOB} reported as spam."));
    assert_eq!(
        h.sent_once("messages.reportSpam"),
        json!({"_": "messages.reportSpam", "peer": input_peer(BOB)})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn report_spam_for_a_supergroup_member() {
    let h = Harness::new().await;
    h.tg.on("channels.reportSpam", &json!(true));
    let out = h
        .call(
            "report_spam",
            json!({"chat_id": SG, "user_id": BOB, "message_ids": [3, 4]}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Reported 2 message(s) of user {BOB} in chat {SG} as spam.")
    );
    assert_eq!(
        h.sent_once("channels.reportSpam"),
        json!({"_": "channels.reportSpam", "channel": input_channel(SUPERGROUP),
            "participant": input_peer(BOB), "id": [3, 4]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn report_spam_refuses_member_reports_in_a_broadcast_channel() {
    let h = Harness::new().await;
    let out = h
        .call(
            "report_spam",
            json!({"chat_id": CH, "user_id": BOB, "message_ids": [3]}),
        )
        .await;
    assert!(out.err().contains("only in supergroups"), "{}", out.text);
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn report_spam_needs_user_id_for_message_ids() {
    let h = Harness::new().await;
    let out = h
        .call("report_spam", json!({"chat_id": SG, "message_ids": [3]}))
        .await;
    assert!(
        out.err().contains("message_ids needs user_id"),
        "{}",
        out.text
    );
    h.assert_no_writes();
}

// --- default permissions, slow mode ---------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_default_chat_permissions_refuses_an_until_date_past_2038() {
    let h = Harness::new().await;
    let out = h
        .call(
            "set_default_chat_permissions",
            json!({"chat_id": SG, "send_media": false, "until_date": 4_102_444_800_i64}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: until_date is out of range. Telegram accepts dates up to \
         2038-01-19T03:14:07+00:00."
    );
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_default_chat_permissions_bans_what_is_not_allowed() {
    let h = Harness::new().await;
    h.tg.on("messages.editChatDefaultBannedRights", &empty_updates());
    let out = h
        .call(
            "set_default_chat_permissions",
            json!({"chat_id": SG, "send_media": false, "send_polls": false}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Default permissions for chat {SG} updated.")
    );
    let req = h.sent_once("messages.editChatDefaultBannedRights");
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
    assert_eq!(
        rights_on(&req["banned_rights"]),
        ["change_info", "pin_messages", "send_media", "send_polls"]
    );
    assert_eq!(req["banned_rights"]["until_date"], 0);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_default_chat_permissions_unchanged_is_not_an_error() {
    let h = Harness::new().await;
    h.tg.fail(
        "messages.editChatDefaultBannedRights",
        400,
        "CHAT_NOT_MODIFIED",
    );
    let out = h
        .call("set_default_chat_permissions", json!({"chat_id": GRP}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Chat {GRP} default permissions unchanged (already matched).")
    );
    assert_eq!(
        h.sent_once("messages.editChatDefaultBannedRights")["peer"],
        input_peer(GROUP)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn toggle_slow_mode_on_and_off() {
    let h = Harness::new().await;
    h.tg.on("channels.toggleSlowMode", &empty_updates());
    let out = h
        .call("toggle_slow_mode", json!({"chat_id": SG, "seconds": 30}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Slow mode enabled for chat {SG} (interval: 30s).")
    );
    let out = h.call("toggle_slow_mode", json!({"chat_id": SG})).await;
    assert_eq!(out.ok(), format!("Slow mode disabled for chat {SG}."));
    let sent = h.sent("channels.toggleSlowMode");
    assert_eq!(
        sent[0],
        json!({"_": "channels.toggleSlowMode", "channel": input_channel(SUPERGROUP), "seconds": 30})
    );
    assert_eq!(sent[1]["seconds"], 0);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn toggle_slow_mode_refuses_a_basic_group() {
    let h = Harness::new().await;
    let out = h
        .call("toggle_slow_mode", json!({"chat_id": GRP, "seconds": 10}))
        .await;
    assert_eq!(
        out.err(),
        "Error: slow mode is only supported for supergroups."
    );
    h.assert_no_writes();
}

// --- edit_admin_rights ----------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_admin_rights_replaces_the_rights() {
    let h = Harness::new().await;
    h.tg.on("channels.editAdmin", &empty_updates());
    let out = h
        .call(
            "edit_admin_rights",
            json!({"chat_id": SG, "user_id": BOB, "pin_messages": true,
                "delete_messages": true, "ban_users": false, "rank": "Mod"}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Admin rights updated for user {BOB} in chat {SG}.")
    );
    let req = h.sent_once("channels.editAdmin");
    assert_eq!(req["user_id"], input_user(BOB));
    assert_eq!(req["rank"], "Mod");
    assert_eq!(
        rights_on(&req["admin_rights"]),
        ["delete_messages", "pin_messages"]
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_admin_rights_patch_keeps_other_rights() {
    let h = Harness::new().await;
    h.tg.on(
        "channels.getParticipant",
        &json!({"_": "channels.channelParticipant",
            "participant": {"_": "channelParticipantAdmin", "user_id": BOB, "promoted_by": ME,
                "date": 1, "rank": "Mod",
                "admin_rights": {"_": "chatAdminRights", "delete_messages": true,
                    "pin_messages": true}},
            "chats": [], "users": [user_json(BOB)]}),
    );
    h.tg.on("channels.editAdmin", &empty_updates());
    let out = h
        .call(
            "edit_admin_rights",
            json!({"chat_id": SG, "user_id": BOB, "mode": "patch",
                "ban_users": true, "pin_messages": false}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!(
            "Admin rights patched for user {BOB} in Supergroup. Turned on: ban_users. \
             Turned off: pin_messages."
        )
    );
    let req = h.sent_once("channels.editAdmin");
    assert_eq!(
        rights_on(&req["admin_rights"]),
        ["ban_users", "delete_messages"]
    );
    assert!(req.get("rank").is_none());
    assert_eq!(
        h.sent_once("channels.getParticipant")["participant"],
        input_peer(BOB)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_admin_rights_patch_refuses_a_plain_member() {
    let h = Harness::new().await;
    h.tg.on("channels.getParticipant", &participant(BOB));
    let out = h
        .call(
            "edit_admin_rights",
            json!({"chat_id": SG, "user_id": BOB, "mode": "patch", "ban_users": true}),
        )
        .await;
    assert!(
        out.err().contains("is not an admin of this chat"),
        "{}",
        out.text
    );
    assert_eq!(h.sent("channels.editAdmin"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_admin_rights_rejects_an_unknown_mode() {
    let h = Harness::new().await;
    let out = h
        .call(
            "edit_admin_rights",
            json!({"chat_id": SG, "user_id": BOB, "mode": "merge"}),
        )
        .await;
    // Argument validation refuses it before the tool runs.
    assert!(
        out.err().contains("Input should be 'replace' or 'patch'"),
        "{}",
        out.text
    );
    h.assert_nothing_sent();
}

// --- title, about, photo --------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_chat_title_of_a_supergroup_and_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("channels.editTitle", &empty_updates());
    h.tg.on("messages.editChatTitle", &empty_updates());
    let out = h
        .call(
            "edit_chat_title",
            json!({"chat_id": SG, "title": "New name"}),
        )
        .await;
    assert_eq!(out.ok(), format!("Chat {SG} title updated to 'New name'."));
    assert_eq!(
        h.sent_once("channels.editTitle"),
        json!({"_": "channels.editTitle", "channel": input_channel(SUPERGROUP), "title": "New name"})
    );
    let out = h
        .call("edit_chat_title", json!({"chat_id": GRP, "title": "Other"}))
        .await;
    out.ok();
    assert_eq!(
        h.sent_once("messages.editChatTitle"),
        json!({"_": "messages.editChatTitle", "chat_id": GROUP, "title": "Other"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_chat_about_sends_the_description() {
    let h = Harness::new().await;
    h.tg.on("messages.editChatAbout", &json!(true));
    let out = h
        .call(
            "edit_chat_about",
            json!({"chat_id": CH, "about": "News here"}),
        )
        .await;
    assert_eq!(out.ok(), format!("Chat {CH} description updated."));
    assert_eq!(
        h.sent_once("messages.editChatAbout"),
        json!({"_": "messages.editChatAbout", "peer": input_peer(CHANNEL), "about": "News here"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_chat_about_too_long() {
    let h = Harness::new().await;
    h.tg.fail("messages.editChatAbout", 400, "CHAT_ABOUT_TOO_LONG");
    let out = h
        .call("edit_chat_about", json!({"chat_id": CH, "about": "x"}))
        .await;
    assert_eq!(
        out.err(),
        "Error: description exceeds Telegram's 255 character limit."
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_chat_photo_of_a_channel_and_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("channels.editPhoto", &empty_updates());
    h.tg.on("messages.editChatPhoto", &empty_updates());
    assert_eq!(
        h.call("delete_chat_photo", json!({"chat_id": CH}))
            .await
            .ok(),
        format!("Chat {CH} photo deleted.")
    );
    assert_eq!(
        h.sent_once("channels.editPhoto"),
        json!({"_": "channels.editPhoto", "channel": input_channel(CHANNEL),
            "photo": {"_": "inputChatPhotoEmpty"}})
    );
    h.call("delete_chat_photo", json!({"chat_id": GRP}))
        .await
        .ok();
    assert_eq!(
        h.sent_once("messages.editChatPhoto"),
        json!({"_": "messages.editChatPhoto", "chat_id": GROUP,
            "photo": {"_": "inputChatPhotoEmpty"}})
    );
}

// --- create, invite, upgrade ----------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_group_with_users() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.createChat",
        &json!({"_": "messages.invitedUsers",
            "updates": {"_": "updates", "updates": [], "users": world_users(),
                "chats": [{"_": "chat", "id": 555, "title": "Team", "date": 1, "version": 1}],
                "date": 1, "seq": 0},
            "missing_invitees": [{"_": "missingInvitee", "user_id": BOB}]}),
    );
    let out = h
        .call(
            "create_group",
            json!({"title": "Team", "user_ids": [ALICE, BOB]}),
        )
        .await;
    let text = out.ok();
    assert!(text.starts_with("Group created with ID: -555."), "{text}");
    assert!(
        text.contains(&format!("privacy settings do not allow it: {BOB}")),
        "{text}"
    );
    let req = h.sent_once("messages.createChat");
    assert_eq!(req["title"], "Team");
    assert_eq!(req["users"], json!([input_user(ALICE), input_user(BOB)]));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_group_reports_peer_flood() {
    let h = Harness::new().await;
    h.tg.fail("messages.createChat", 400, "PEER_FLOOD");
    let out = h
        .call(
            "create_group",
            json!({"title": "Team", "user_ids": [ALICE]}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: Cannot create group due to Telegram limits. Try again later."
    );
    assert_eq!(h.sent("messages.createChat").len(), 1);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_channel_and_megagroup() {
    let h = Harness::new().await;
    h.tg.on(
        "channels.createChannel",
        &json!({"_": "updates", "updates": [], "users": [],
            "chats": [{"_": "channel", "id": 777, "access_hash": 7770, "title": "Fresh",
                "megagroup": true, "date": 1}],
            "date": 1, "seq": 0}),
    );
    let out = h
        .call(
            "create_channel",
            json!({"title": "Fresh", "about": "About it", "megagroup": true}),
        )
        .await;
    assert_eq!(out.ok(), "Channel 'Fresh' created with ID: -1000000000777");
    let req = h.sent_once("channels.createChannel");
    assert_eq!(req["title"], "Fresh");
    assert_eq!(req["about"], "About it");
    assert_eq!(req["megagroup"], true);
    assert!(req.get("broadcast").is_none());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn invite_to_a_supergroup() {
    let h = Harness::new().await;
    h.tg.on(
        "channels.inviteToChannel",
        &json!({"_": "messages.invitedUsers",
            "updates": {"_": "updates", "updates": [], "users": [], "chats": [], "date": 1, "seq": 0},
            "missing_invitees": []}),
    );
    let out = h
        .call(
            "invite_to_group",
            json!({"group_id": SG, "user_ids": [ALICE, BOB]}),
        )
        .await;
    assert!(
        out.ok()
            .starts_with("Successfully invited 0 users to Supergroup"),
        "{}",
        out.text
    );
    let req = h.sent_once("channels.inviteToChannel");
    assert_eq!(req["channel"], input_channel(SUPERGROUP));
    assert_eq!(req["users"], json!([input_user(ALICE), input_user(BOB)]));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn invite_to_a_basic_group_one_by_one() {
    let h = Harness::new().await;
    h.tg.once(
        "messages.addChatUser",
        &json!({"_": "messages.invitedUsers",
            "updates": {"_": "updates", "updates": [], "users": [], "chats": [], "date": 1, "seq": 0},
            "missing_invitees": []}),
    );
    h.tg.fail("messages.addChatUser", 400, "USER_ALREADY_PARTICIPANT");
    let out = h
        .call(
            "invite_to_group",
            json!({"group_id": GRP, "user_ids": [ALICE, BOB]}),
        )
        .await;
    assert_eq!(
        out.ok(),
        "Successfully invited 1 users to Group (1 already a participant)"
    );
    let sent = h.sent("messages.addChatUser");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["chat_id"], GROUP);
    assert_eq!(sent[0]["user_id"], input_user(ALICE));
    assert_eq!(sent[1]["user_id"], input_user(BOB));
    assert_eq!(sent[0]["fwd_limit"], 100);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn upgrade_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.migrateChat",
        &json!({"_": "updates", "updates": [], "users": [],
            "chats": [{"_": "channel", "id": 888, "access_hash": 8880, "title": "Group",
                "megagroup": true, "date": 1}],
            "date": 1, "seq": 0}),
    );
    let out = h
        .call("upgrade_group_to_supergroup", json!({"chat_id": GRP}))
        .await;
    assert_eq!(
        out.ok(),
        "Group 'Group' upgraded to supergroup with ID: -1000000000888"
    );
    assert_eq!(
        h.sent_once("messages.migrateChat"),
        json!({"_": "messages.migrateChat", "chat_id": GROUP})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn upgrade_of_a_supergroup_sends_nothing() {
    let h = Harness::new().await;
    let out = h
        .call("upgrade_group_to_supergroup", json!({"chat_id": SG}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Chat {SG} is already a supergroup (ID: {SG}).")
    );
    h.assert_no_writes();
    let out = h
        .call("upgrade_group_to_supergroup", json!({"chat_id": CH}))
        .await;
    assert!(out.err().contains("broadcast channel"), "{}", out.text);
}

// --- invite links ---------------------------------------------------------------------

fn exported(link: &str) -> Value {
    json!({"_": "chatInviteExported", "link": link, "admin_id": ME, "date": 1})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_chat_invite_with_settings() {
    let h = Harness::new().await;
    h.tg.on("messages.exportChatInvite", &exported("https://t.me/+abc"));
    let out = h
        .call(
            "export_chat_invite",
            json!({"chat_id": SG, "usage_limit": 5, "request_needed": false, "title": "Promo"}),
        )
        .await;
    let text = out.ok();
    assert!(text.starts_with("https://t.me/+abc\n("), "{text}");
    assert!(text.contains("usage limit 5"), "{text}");
    assert!(text.contains("title 'Promo'"), "{text}");
    let req = h.sent_once("messages.exportChatInvite");
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
    assert_eq!(req["usage_limit"], 5);
    assert_eq!(req["title"], "Promo");
    assert!(req.get("request_needed").is_none());
    assert!(req.get("legacy_revoke_permanent").is_none());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_invite_link_plain() {
    let h = Harness::new().await;
    h.tg.on("messages.exportChatInvite", &exported("https://t.me/+xyz"));
    let out = h.call("get_invite_link", json!({"chat_id": GRP})).await;
    assert_eq!(out.ok(), "https://t.me/+xyz");
    assert_eq!(
        h.sent_once("messages.exportChatInvite"),
        json!({"_": "messages.exportChatInvite", "peer": input_peer(GROUP)})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_chat_invite_failure_is_an_error() {
    let h = Harness::new().await;
    h.tg.fail("messages.exportChatInvite", 400, "CHAT_ADMIN_REQUIRED");
    let out = h.call("export_chat_invite", json!({"chat_id": SG})).await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn join_chat_by_link_imports_the_hash() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.checkChatInvite",
        &json!({"_": "chatInvite", "title": "Club", "photo": {"_": "photoEmpty", "id": 0},
            "participants_count": 4, "color": 0}),
    );
    h.tg.on(
        "messages.importChatInvite",
        &json!({"_": "messages.chatInviteJoinResultOk",
            "updates": {"_": "updates", "updates": [], "users": [],
                "chats": [{"_": "channel", "id": 999, "access_hash": 9990, "title": "Club",
                    "megagroup": true, "date": 1}],
                "date": 1, "seq": 0}}),
    );
    let out = h
        .call(
            "join_chat_by_link",
            json!({"link": "https://t.me/+HashValue"}),
        )
        .await;
    assert_eq!(out.ok(), "Successfully joined chat: Club");
    assert_eq!(h.sent_once("messages.checkChatInvite")["hash"], "HashValue");
    assert_eq!(
        h.sent_once("messages.importChatInvite")["hash"],
        "HashValue"
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn join_chat_by_link_when_already_a_member() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.checkChatInvite",
        &json!({"_": "chatInviteAlready", "chat": chat_json(SUPERGROUP)}),
    );
    let out = h
        .call(
            "join_chat_by_link",
            json!({"link": "t.me/joinchat/OldHash"}),
        )
        .await;
    assert_eq!(
        out.ok(),
        "You are already a member of this chat: Supergroup"
    );
    assert_eq!(h.sent("messages.importChatInvite"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn import_chat_invite_strips_the_plus() {
    let h = Harness::new().await;
    h.tg.fail("messages.checkChatInvite", 400, "INVITE_HASH_INVALID");
    h.tg.on(
        "messages.importChatInvite",
        &json!({"_": "messages.chatInviteJoinResultOk",
            "updates": {"_": "updates", "updates": [], "users": [],
                "chats": [chat_json(GROUP)], "date": 1, "seq": 0}}),
    );
    let out = h.call("import_chat_invite", json!({"hash": "+Abc"})).await;
    assert_eq!(out.ok(), "Successfully joined chat: Group");
    assert_eq!(
        h.sent_once("messages.importChatInvite"),
        json!({"_": "messages.importChatInvite", "hash": "Abc"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn import_chat_invite_expired() {
    let h = Harness::new().await;
    h.tg.fail("messages.checkChatInvite", 400, "INVITE_HASH_EXPIRED");
    h.tg.fail("messages.importChatInvite", 400, "INVITE_HASH_EXPIRED");
    let out = h.call("import_chat_invite", json!({"hash": "Abc"})).await;
    assert_eq!(
        out.err(),
        "Error: The invite hash has expired and is no longer valid."
    );
    assert_eq!(h.sent("messages.importChatInvite").len(), 1);
}

// --- chat settings: pin, unread, auto-delete, notifications ---------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn pin_and_unpin_a_chat() {
    let h = Harness::new().await;
    h.tg.on("messages.toggleDialogPin", &json!(true));
    assert_eq!(
        h.call("pin_chat", json!({"chat_id": ALICE})).await.ok(),
        format!("Chat {ALICE} pinned.")
    );
    assert_eq!(
        h.call("pin_chat", json!({"chat_id": SG, "pinned": false}))
            .await
            .ok(),
        format!("Chat {SG} unpinned.")
    );
    let sent = h.sent("messages.toggleDialogPin");
    assert_eq!(
        sent[0],
        json!({"_": "messages.toggleDialogPin", "pinned": true,
            "peer": {"_": "inputDialogPeer", "peer": input_peer(ALICE)}})
    );
    assert!(sent[1].get("pinned").is_none());
    assert_eq!(sent[1]["peer"]["peer"], input_peer(SUPERGROUP));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn pin_chat_too_many_is_an_error() {
    let h = Harness::new().await;
    h.tg.fail("messages.toggleDialogPin", 400, "PINNED_DIALOGS_TOO_MUCH");
    let out = h.call("pin_chat", json!({"chat_id": ALICE})).await;
    assert!(out.err().contains("Too many pinned chats"), "{}", out.text);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mark_chat_unread_and_back() {
    let h = Harness::new().await;
    h.tg.on("messages.markDialogUnread", &json!(true));
    assert_eq!(
        h.call("mark_chat_unread", json!({"chat_id": GRP}))
            .await
            .ok(),
        format!("Chat {GRP} marked as unread.")
    );
    assert_eq!(
        h.call("mark_chat_unread", json!({"chat_id": GRP, "unread": false}))
            .await
            .ok(),
        format!("Unread mark removed from chat {GRP}.")
    );
    let sent = h.sent("messages.markDialogUnread");
    assert_eq!(sent[0]["unread"], true);
    assert_eq!(sent[0]["peer"]["peer"], input_peer(GROUP));
    assert!(sent[1].get("unread").is_none());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_auto_delete_for_a_chat_and_by_default() {
    let h = Harness::new().await;
    h.tg.on("messages.setHistoryTTL", &empty_updates());
    h.tg.on("messages.setDefaultHistoryTTL", &json!(true));
    let out = h
        .call("set_auto_delete", json!({"chat_id": ALICE, "period": "1d"}))
        .await;
    assert!(
        out.ok().starts_with(&format!(
            "New messages in chat {ALICE} are now deleted automatically after"
        )),
        "{}",
        out.text
    );
    assert_eq!(
        h.sent_once("messages.setHistoryTTL"),
        json!({"_": "messages.setHistoryTTL", "peer": input_peer(ALICE), "period": 86400})
    );
    let out = h.call("set_auto_delete", json!({"period": "off"})).await;
    assert_eq!(out.ok(), "Auto-delete turned off for new chats.");
    assert_eq!(
        h.sent_once("messages.setDefaultHistoryTTL"),
        json!({"_": "messages.setDefaultHistoryTTL", "period": 0})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_auto_delete_rejects_a_bad_period() {
    let h = Harness::new().await;
    let out = h
        .call(
            "set_auto_delete",
            json!({"chat_id": ALICE, "period": "soon"}),
        )
        .await;
    out.err();
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_notify_settings_of_a_chat() {
    let h = Harness::new().await;
    h.tg.on(
        "account.getNotifySettings",
        &json!({"_": "peerNotifySettings", "mute_until": 2_147_483_647, "show_previews": false}),
    );
    let out = h
        .call("get_notify_settings", json!({"chat_id": ALICE}))
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["muted"], true);
    assert_eq!(v["mute_until"], "forever");
    assert_eq!(v["show_previews"], false);
    assert_eq!(v["chat_id"], ALICE.to_string());
    assert_eq!(
        h.sent_once("account.getNotifySettings")["peer"],
        json!({"_": "inputNotifyPeer", "peer": input_peer(ALICE)})
    );
}

// --- mute, archive, subscribe ---------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mute_forever_and_unmute() {
    let h = Harness::new().await;
    h.tg.on("account.updateNotifySettings", &json!(true));
    assert_eq!(
        h.call("mute_chat", json!({"chat_id": SG, "show_previews": false}))
            .await
            .ok(),
        format!("Chat {SG} muted. Message previews are hidden.")
    );
    assert_eq!(
        h.call("unmute_chat", json!({"chat_id": SG})).await.ok(),
        format!("Chat {SG} unmuted.")
    );
    let sent = h.sent("account.updateNotifySettings");
    assert_eq!(
        sent[0],
        json!({"_": "account.updateNotifySettings",
            "peer": {"_": "inputNotifyPeer", "peer": input_peer(SUPERGROUP)},
            "settings": {"_": "inputPeerNotifySettings", "show_previews": false,
                "mute_until": 2_147_483_647}})
    );
    assert_eq!(sent[1]["settings"]["mute_until"], 0);
    assert!(sent[1]["settings"].get("show_previews").is_none());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mute_for_a_while() {
    let h = Harness::new().await;
    h.tg.on("account.updateNotifySettings", &json!(true));
    let out = h
        .call("mute_chat", json!({"chat_id": ALICE, "mute_for": "8h"}))
        .await;
    assert!(
        out.ok().starts_with(&format!("Chat {ALICE} muted until ")),
        "{}",
        out.text
    );
    let until = h.sent_once("account.updateNotifySettings")["settings"]["mute_until"]
        .as_i64()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let now = i64::try_from(now).unwrap();
    assert!((until - now - 8 * 3600).abs() < 60, "{until}");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn archive_and_unarchive() {
    let h = Harness::new().await;
    h.tg.on("folders.editPeerFolders", &empty_updates());
    assert_eq!(
        h.call("archive_chat", json!({"chat_id": ALICE})).await.ok(),
        format!("Chat {ALICE} archived.")
    );
    assert_eq!(
        h.call("unarchive_chat", json!({"chat_id": ALICE}))
            .await
            .ok(),
        format!("Chat {ALICE} unarchived.")
    );
    let sent = h.sent("folders.editPeerFolders");
    assert_eq!(
        sent[0]["folder_peers"],
        json!([{"_": "inputFolderPeer", "peer": input_peer(ALICE), "folder_id": 1}])
    );
    assert_eq!(sent[1]["folder_peers"][0]["folder_id"], 0);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn archive_reports_telegram_errors() {
    let h = Harness::new().await;
    h.tg.fail("folders.editPeerFolders", 400, "PEER_ID_INVALID");
    let out = h.call("archive_chat", json!({"chat_id": ALICE})).await;
    out.err();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn subscribe_public_channel_joins() {
    let h = Harness::new().await;
    h.tg.on(
        "channels.joinChannel",
        &json!({"_": "messages.chatInviteJoinResultOk", "updates": empty_updates()}),
    );
    let out = h
        .call("subscribe_public_channel", json!({"channel": "@channel"}))
        .await;
    assert_eq!(out.ok(), "Subscribed to Channel.");
    assert_eq!(
        h.sent_once("channels.joinChannel"),
        json!({"_": "channels.joinChannel", "channel": input_channel(CHANNEL)})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn subscribe_public_channel_already_a_member() {
    let h = Harness::new().await;
    h.tg.fail("channels.joinChannel", 400, "USER_ALREADY_PARTICIPANT");
    let out = h
        .call("subscribe_public_channel", json!({"channel": CH}))
        .await;
    assert_eq!(out.ok(), "Already subscribed to Channel.");
}

// --- forum topics ---------------------------------------------------------------------

/// The supergroup as a forum.
fn forum(h: &Harness) {
    let mut sg = chat_json(SUPERGROUP);
    sg["forum"] = json!(true);
    let reply = json!({"_": "messages.chats", "chats": [sg]});
    h.tg.on("channels.getChannels", &reply);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_forum_topic_in_a_forum() {
    let h = Harness::new().await;
    forum(&h);
    h.tg.on(
        "messages.createForumTopic",
        &updates_json(vec![
            json!({"_": "updateMessageID", "id": 77, "random_id": 1}),
        ]),
    );
    let out = h
        .call(
            "create_forum_topic",
            json!({"chat_id": SG, "title": "Releases", "icon_color": 7_322_096}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"][0]["chat_id"], SG);
    assert_eq!(v["results"][0]["title"], "Releases");
    assert_eq!(v["results"][0]["topic_id"], 77);
    let req = h.sent_once("messages.createForumTopic");
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
    assert_eq!(req["title"], "Releases");
    assert_eq!(req["icon_color"], 7_322_096);
    assert!(req["random_id"].is_i64());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_forum_topic_needs_a_forum() {
    let h = Harness::new().await;
    let out = h
        .call("create_forum_topic", json!({"chat_id": SG, "title": "x"}))
        .await;
    assert!(
        out.err().contains("does not have forum topics enabled"),
        "{}",
        out.text
    );
    assert_eq!(h.sent("messages.createForumTopic"), Vec::<Value>::new());
    let out = h
        .call("create_forum_topic", json!({"chat_id": GRP, "title": "x"}))
        .await;
    assert_eq!(out.err(), "Error: The specified chat is not a supergroup.");
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_forum_topic_sends_closing_on_its_own() {
    let h = Harness::new().await;
    forum(&h);
    h.tg.on("messages.editForumTopic", &empty_updates());
    let out = h
        .call(
            "edit_forum_topic",
            json!({"chat_id": SG, "topic_id": 77, "title": "Renamed", "closed": true}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"][0]["title"], "Renamed");
    assert_eq!(v["results"][0]["closed"], true);
    let sent = h.sent("messages.editForumTopic");
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0],
        json!({"_": "messages.editForumTopic", "peer": input_peer(SUPERGROUP),
            "topic_id": 77, "title": "Renamed"})
    );
    assert_eq!(
        sent[1],
        json!({"_": "messages.editForumTopic", "peer": input_peer(SUPERGROUP),
            "topic_id": 77, "closed": true})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_forum_topic_until_nothing_is_left() {
    let h = Harness::new().await;
    forum(&h);
    h.tg.once(
        "messages.deleteTopicHistory",
        &json!({"_": "messages.affectedHistory", "pts": 2, "pts_count": 1, "offset": 5}),
    );
    h.tg.on("messages.deleteTopicHistory", &affected_history());
    let out = h
        .call("delete_forum_topic", json!({"chat_id": SG, "topic_id": 77}))
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"][0]["deleted"], true);
    assert_eq!(v["results"][0]["batches"], 2);
    let sent = h.sent("messages.deleteTopicHistory");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["top_msg_id"], 77);
    assert_eq!(sent[0]["peer"], input_peer(SUPERGROUP));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn enable_forum_topics_on_a_supergroup() {
    let h = Harness::new().await;
    h.tg.on("channels.toggleForum", &empty_updates());
    let out = h.call("enable_forum_topics", json!({"chat_id": SG})).await;
    assert_eq!(out.ok(), "Forum topics enabled for Supergroup.");
    assert_eq!(
        h.sent_once("channels.toggleForum"),
        json!({"_": "channels.toggleForum", "channel": input_channel(SUPERGROUP),
            "enabled": true, "tabs": true, "sidebar": false})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn enable_forum_topics_when_already_on() {
    let h = Harness::new().await;
    forum(&h);
    let out = h.call("enable_forum_topics", json!({"chat_id": SG})).await;
    assert_eq!(out.ok(), "Forum topics already enabled for Supergroup.");
    assert_eq!(h.sent("channels.toggleForum"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mark_topic_as_read_reads_up_to_the_top_message() {
    let h = Harness::new().await;
    forum(&h);
    h.tg.on(
        "messages.getForumTopicsByID",
        &json!({"_": "messages.forumTopics", "count": 1, "pts": 1,
            "topics": [{"_": "forumTopic", "id": 77, "date": 1, "peer": peer_channel(SUPERGROUP),
                "title": "T", "icon_color": 0, "top_message": 120,
                "read_inbox_max_id": 0, "read_outbox_max_id": 0, "unread_count": 3,
                "unread_mentions_count": 0, "unread_reactions_count": 0, "from_id": peer_user(ME),
                "notify_settings": {"_": "peerNotifySettings"}}],
            "messages": [], "chats": [], "users": []}),
    );
    h.tg.on("messages.readDiscussion", &json!(true));
    let out = h
        .call("mark_topic_as_read", json!({"chat_id": SG, "topic_id": 77}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Marked all messages as read in topic 77 of chat {SG}.")
    );
    assert_eq!(
        h.sent_once("messages.getForumTopicsByID")["topics"],
        json!([77])
    );
    assert_eq!(
        h.sent_once("messages.readDiscussion"),
        json!({"_": "messages.readDiscussion", "peer": input_peer(SUPERGROUP),
            "msg_id": 77, "read_max_id": 120})
    );
}

// --- invite links and join requests ---------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn handle_one_join_request() {
    let h = Harness::new().await;
    h.tg.on("messages.hideChatJoinRequest", &empty_updates());
    let out = h
        .call(
            "handle_join_requests",
            json!({"chat_id": SG, "action": "approve", "user_id": BOB}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Approved the join request of user {BOB} in chat {SG}.")
    );
    assert_eq!(
        h.sent_once("messages.hideChatJoinRequest"),
        json!({"_": "messages.hideChatJoinRequest", "approved": true,
            "peer": input_peer(SUPERGROUP), "user_id": input_user(BOB)})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn decline_all_join_requests_from_one_link() {
    let h = Harness::new().await;
    h.tg.on("messages.hideAllChatJoinRequests", &empty_updates());
    let out = h
        .call(
            "handle_join_requests",
            json!({"chat_id": SG, "action": "decline", "all": true, "link": "+abc"}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Declined all pending join requests made with https://t.me/+abc in chat {SG}.")
    );
    let req = h.sent_once("messages.hideAllChatJoinRequests");
    assert!(req.get("approved").is_none());
    assert_eq!(req["link"], "https://t.me/+abc");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn handle_join_requests_argument_errors() {
    let h = Harness::new().await;
    let out = h
        .call(
            "handle_join_requests",
            json!({"chat_id": SG, "action": "maybe", "user_id": BOB}),
        )
        .await;
    assert!(out.err().contains("Unknown action 'maybe'"), "{}", out.text);
    let out = h
        .call(
            "handle_join_requests",
            json!({"chat_id": SG, "action": "approve", "user_id": BOB, "all": true}),
        )
        .await;
    assert!(out.err().contains("not both"), "{}", out.text);
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn handle_join_request_without_a_pending_request() {
    let h = Harness::new().await;
    h.tg.fail(
        "messages.hideChatJoinRequest",
        400,
        "HIDE_REQUESTER_MISSING",
    );
    let out = h
        .call(
            "handle_join_requests",
            json!({"chat_id": SG, "action": "approve", "user_id": BOB}),
        )
        .await;
    assert!(
        out.err().contains("has no pending join request"),
        "{}",
        out.text
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_join_requests_with_a_page_cursor() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getChatInviteImporters",
        &json!({"_": "messages.chatInviteImporters", "count": 3,
            "importers": [{"_": "chatInviteImporter", "requested": true, "user_id": BOB,
                "date": 1_700_000_000, "about": "let me in"}],
            "users": [user_json(BOB)]}),
    );
    let out = h
        .call("list_join_requests", json!({"chat_id": SG, "limit": 1}))
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["total"], 3);
    assert_eq!(v["requests"][0]["about"], "let me in");
    assert_eq!(v["next_offset"], format!("1700000000:{BOB}"));
    let req = h.sent_once("messages.getChatInviteImporters");
    assert_eq!(req["requested"], true);
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
    assert_eq!(req["limit"], 1);
    assert_eq!(req["offset_user"], json!({"_": "inputUserEmpty"}));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_invite_links_of_a_chat() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getExportedChatInvites",
        &json!({"_": "messages.exportedChatInvites", "count": 1,
            "invites": [{"_": "chatInviteExported", "permanent": true, "link": "https://t.me/+p",
                "admin_id": ME, "date": 1_700_000_000, "usage": 4}],
            "users": [user_json(ME)]}),
    );
    let out = h.call("list_invite_links", json!({"chat_id": SG})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["links"][0]["link"], "https://t.me/+p");
    assert_eq!(v["links"][0]["permanent"], true);
    assert_eq!(v["links"][0]["usage"], 4);
    let req = h.sent_once("messages.getExportedChatInvites");
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
    assert_eq!(req["admin_id"], json!({"_": "inputUserSelf"}));
    assert_eq!(req["limit"], 50);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_invite_link_revokes() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.editExportedChatInvite",
        &json!({"_": "messages.exportedChatInvite",
            "invite": {"_": "chatInviteExported", "revoked": true, "link": "https://t.me/+abc",
                "admin_id": ME, "date": 1},
            "users": []}),
    );
    let out = h
        .call(
            "edit_invite_link",
            json!({"chat_id": SG, "link": "t.me/+abc", "revoke": true}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["invite"]["revoked"], true);
    let req = h.sent_once("messages.editExportedChatInvite");
    assert_eq!(req["revoked"], true);
    assert_eq!(req["link"], "https://t.me/+abc");
    assert_eq!(req["peer"], input_peer(SUPERGROUP));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_invite_link_with_nothing_to_change() {
    let h = Harness::new().await;
    let out = h
        .call("edit_invite_link", json!({"chat_id": SG, "link": "+abc"}))
        .await;
    assert!(out.err().contains("nothing to change"), "{}", out.text);
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_one_invite_link_and_all_revoked() {
    let h = Harness::new().await;
    h.tg.on("messages.deleteExportedChatInvite", &json!(true));
    h.tg.on("messages.deleteRevokedExportedChatInvites", &json!(true));
    let out = h
        .call("delete_invite_link", json!({"chat_id": SG, "link": "abc"}))
        .await;
    assert_eq!(
        out.ok(),
        format!("Invite link https://t.me/+abc deleted from chat {SG}.")
    );
    assert_eq!(
        h.sent_once("messages.deleteExportedChatInvite"),
        json!({"_": "messages.deleteExportedChatInvite", "peer": input_peer(SUPERGROUP),
            "link": "https://t.me/+abc"})
    );
    let out = h
        .call(
            "delete_invite_link",
            json!({"chat_id": SG, "all_revoked": true}),
        )
        .await;
    assert_eq!(
        out.ok(),
        format!("Deleted your revoked invite links in chat {SG}.")
    );
    assert_eq!(
        h.sent_once("messages.deleteRevokedExportedChatInvites")["admin_id"],
        json!({"_": "inputUserSelf"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_invite_link_needs_exactly_one_choice() {
    let h = Harness::new().await;
    let out = h.call("delete_invite_link", json!({"chat_id": SG})).await;
    assert!(
        out.err().contains("pass link, or all_revoked=True"),
        "{}",
        out.text
    );
    h.assert_no_writes();
}

// --- folders --------------------------------------------------------------------------

fn folder(id: i64, title: &str, include: Vec<Value>) -> Value {
    json!({"_": "dialogFilter", "id": id,
        "title": {"_": "textWithEntities", "text": title, "entities": []},
        "pinned_peers": [], "include_peers": include, "exclude_peers": []})
}

fn filters(list: Vec<Value>) -> Value {
    let mut all = vec![json!({"_": "dialogFilterDefault"})];
    all.extend(list);
    json!({"_": "messages.dialogFilters", "filters": all})
}

fn app_config(folders_limit: i64) -> Value {
    json!({"_": "help.appConfig", "hash": 1, "config": {"_": "jsonObject", "value": [
        {"_": "jsonObjectValue", "key": "dialog_filters_limit_default",
            "value": {"_": "jsonNumber", "value": folders_limit}}]}})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_folder_takes_the_first_free_id() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(2, "Work", vec![])]),
    );
    h.tg.on("help.getAppConfig", &app_config(10));
    h.tg.on("messages.updateDialogFilter", &json!(true));
    let out = h
        .call(
            "create_folder",
            json!({"title": "Friends", "emoticon": "🙂", "chat_ids": [ALICE], "contacts": true}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["folder_id"], 3);
    assert_eq!(v["included_chats_count"], 1);
    let req = h.sent_once("messages.updateDialogFilter");
    assert_eq!(req["id"], 3);
    let f = &req["filter"];
    assert_eq!(f["title"]["text"], "Friends");
    assert_eq!(f["emoticon"], "🙂");
    assert_eq!(f["contacts"], true);
    assert_eq!(f["exclude_archived"], true);
    assert!(f.get("groups").is_none());
    assert_eq!(f["include_peers"], json!([input_peer(ALICE)]));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_folder_snapshot_explains_why_it_cannot_be_taken() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(
            4,
            "Saved",
            vec![json!({"_": "inputPeerSelf"})],
        )]),
    );
    // Telegram does not return the own account.
    h.tg.on("users.getUsers", &json!([]));
    let out = h.call("get_folder_snapshot", json!({})).await;
    assert_eq!(
        out.err(),
        "Error: Account identity is unavailable; snapshot would be incomplete."
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn update_folder_renames_and_keeps_the_chats() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(4, "Work", vec![input_peer(ALICE)])]),
    );
    h.tg.on("messages.updateDialogFilter", &json!(true));
    let out = h
        .call(
            "update_folder",
            json!({"folder_id": 4, "patch": {"title": "Play", "contacts": true}}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["success"], true);
    assert_eq!(v["changed"], true);
    let req = h.sent_once("messages.updateDialogFilter");
    assert_eq!(req["id"], 4);
    assert_eq!(req["filter"]["title"]["text"], "Play");
    assert_eq!(req["filter"]["contacts"], true);
    assert_eq!(req["filter"]["include_peers"], json!([input_peer(ALICE)]));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn update_folder_refuses_a_stale_revision() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(4, "Work", vec![input_peer(ALICE)])]),
    );
    let out = h
        .call(
            "update_folder",
            json!({"folder_id": 4, "patch": {"title": "Play"}, "expected_revision": "old"}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: folder changed since the snapshot; read a fresh snapshot first."
    );
    assert_eq!(h.sent("messages.updateDialogFilter"), Vec::<Value>::new());
    // An unknown folder is refused too.
    let out = h
        .call(
            "update_folder",
            json!({"folder_id": 9, "patch": {"title": "X"}}),
        )
        .await;
    assert_eq!(out.err(), "Error: folder 9 not found.");
    assert_eq!(h.sent("messages.updateDialogFilter"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_folder_invite_shares_the_groups_and_channels() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(
            5,
            "News",
            vec![input_peer(SUPERGROUP), input_peer(CHANNEL)],
        )]),
    );
    h.tg.on("messages.updateDialogFilter", &json!(true));
    h.tg.on(
        "chatlists.exportChatlistInvite",
        &json!({"_": "chatlists.exportedChatlistInvite",
            "filter": {"_": "dialogFilterChatlist", "id": 5,
                "title": {"_": "textWithEntities", "text": "News", "entities": []},
                "pinned_peers": [], "include_peers": []},
            "invite": {"_": "exportedChatlistInvite", "title": "",
                "url": "https://t.me/addlist/AbCd", "peers": []}}),
    );
    let out = h
        .call("export_folder_invite", json!({"folder_id": 5}))
        .await;
    assert_eq!(
        out.ok(),
        "Invite link for folder 'News' (ID 5): https://t.me/addlist/AbCd (2 chats)."
    );
    // The plain folder is turned into a shareable one first.
    let put = h.sent_once("messages.updateDialogFilter");
    assert_eq!(put["filter"]["_"], "dialogFilterChatlist");
    let req = h.sent_once("chatlists.exportChatlistInvite");
    assert_eq!(
        req["chatlist"],
        json!({"_": "inputChatlistDialogFilter", "filter_id": 5})
    );
    assert_eq!(
        req["peers"],
        json!([input_peer(SUPERGROUP), input_peer(CHANNEL)])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_folder_invite_turns_the_folder_back_when_sharing_fails() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(5, "News", vec![input_peer(CHANNEL)])]),
    );
    h.tg.on("messages.updateDialogFilter", &json!(true));
    h.tg.fail("chatlists.exportChatlistInvite", 400, "CHATLISTS_TOO_MUCH");
    let out = h
        .call("export_folder_invite", json!({"folder_id": 5}))
        .await;
    out.err();
    let puts = h.sent("messages.updateDialogFilter");
    assert_eq!(puts.len(), 2);
    assert_eq!(puts[0]["filter"]["_"], "dialogFilterChatlist");
    assert_eq!(puts[1]["filter"]["_"], "dialogFilter");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_chat_photo_uploads_and_sets_the_photo() {
    let h = Harness::new().await;
    let photo = files_root().join("group.jpg");
    std::fs::write(&photo, b"\xff\xd8\xff\xe0 not really a jpeg").unwrap();
    let photo = photo.to_str().unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on("channels.editPhoto", &empty_updates());
    h.tg.on("messages.editChatPhoto", &empty_updates());
    let out = h
        .call(
            "edit_chat_photo",
            json!({"chat_id": SG, "file_path": photo}),
        )
        .await;
    let shown = tg_core::files::canonicalize(std::path::Path::new(photo)).unwrap();
    assert_eq!(
        out.ok(),
        format!("Chat {SG} photo updated from {}.", shown.display())
    );
    let part = h.sent_once("upload.saveFilePart");
    let req = h.sent_once("channels.editPhoto");
    assert_eq!(req["channel"], input_channel(SUPERGROUP));
    assert_eq!(req["photo"]["_"], "inputChatUploadedPhoto");
    assert_eq!(req["photo"]["file"]["id"], part["file_id"]);
    let out = h
        .call(
            "edit_chat_photo",
            json!({"chat_id": GRP, "file_path": photo}),
        )
        .await;
    out.ok();
    assert_eq!(h.sent_once("messages.editChatPhoto")["chat_id"], GROUP);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_chat_photo_refuses_a_user_before_uploading() {
    let h = Harness::new().await;
    let photo = files_root().join("user.jpg");
    std::fs::write(&photo, b"jpeg").unwrap();
    let out = h
        .call(
            "edit_chat_photo",
            json!({"chat_id": ALICE, "file_path": photo.to_str().unwrap()}),
        )
        .await;
    assert!(
        out.err()
            .starts_with("Error: Cannot edit photo for this entity type"),
        "{}",
        out.text
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn create_folder_stops_at_the_limit() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(2, "Work", vec![])]),
    );
    h.tg.on("help.getAppConfig", &app_config(1));
    let out = h.call("create_folder", json!({"title": "More"})).await;
    assert!(out.err().contains("folder limit of 1"), "{}", out.text);
    assert_eq!(h.sent("messages.updateDialogFilter"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn add_chat_to_folder_keeps_the_other_chats() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(4, "Work", vec![input_peer(ALICE)])]),
    );
    h.tg.on("messages.updateDialogFilter", &json!(true));
    let out = h
        .call(
            "add_chat_to_folder",
            json!({"folder_id": 4, "chat_id": SG, "pinned": true}),
        )
        .await;
    assert_eq!(out.ok(), format!("Chat {SG} added to folder 4 (pinned)."));
    let req = h.sent_once("messages.updateDialogFilter");
    assert_eq!(req["id"], 4);
    assert_eq!(
        req["filter"]["include_peers"],
        json!([input_peer(ALICE), input_peer(SUPERGROUP)])
    );
    assert_eq!(
        req["filter"]["pinned_peers"],
        json!([input_peer(SUPERGROUP)])
    );
    assert_eq!(req["filter"]["title"]["text"], "Work");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn add_chat_to_folder_already_there_sends_nothing() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(4, "Work", vec![input_peer(ALICE)])]),
    );
    let out = h
        .call(
            "add_chat_to_folder",
            json!({"folder_id": 4, "chat_id": ALICE}),
        )
        .await;
    assert_eq!(out.ok(), format!("Chat {ALICE} is already in folder 4."));
    assert_eq!(h.sent("messages.updateDialogFilter"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn remove_chat_from_folder() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(
            4,
            "Work",
            vec![input_peer(ALICE), input_peer(SUPERGROUP)],
        )]),
    );
    h.tg.on("messages.updateDialogFilter", &json!(true));
    let out = h
        .call(
            "remove_chat_from_folder",
            json!({"folder_id": 4, "chat_id": ALICE}),
        )
        .await;
    assert_eq!(out.ok(), format!("Chat {ALICE} removed from folder 4."));
    assert_eq!(
        h.sent_once("messages.updateDialogFilter")["filter"]["include_peers"],
        json!([input_peer(SUPERGROUP)])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_folder_sends_an_empty_filter() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(4, "Work", vec![])]),
    );
    h.tg.on("messages.updateDialogFilter", &json!(true));
    let out = h.call("delete_folder", json!({"folder_id": 4})).await;
    assert_eq!(
        out.ok(),
        "Folder 'Work' (ID 4) deleted. Chats are preserved."
    );
    assert_eq!(
        h.sent_once("messages.updateDialogFilter"),
        json!({"_": "messages.updateDialogFilter", "id": 4})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_folder_refuses_system_folders() {
    let h = Harness::new().await;
    let out = h.call("delete_folder", json!({"folder_id": 1})).await;
    assert!(
        out.err()
            .starts_with("Error: Cannot delete system folder (ID 1)"),
        "{}",
        out.text
    );
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn reorder_folders_needs_every_id() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(2, "A", vec![]), folder(3, "B", vec![])]),
    );
    h.tg.on("messages.updateDialogFiltersOrder", &json!(true));
    let out = h.call("reorder_folders", json!({"folder_ids": [3]})).await;
    assert_eq!(
        out.err(),
        "Error: All folder IDs must be included. Missing: {2}"
    );
    assert_eq!(
        h.sent("messages.updateDialogFiltersOrder"),
        Vec::<Value>::new()
    );
    let out = h
        .call("reorder_folders", json!({"folder_ids": [3, 2]}))
        .await;
    assert_eq!(out.ok(), "Folders reordered: [3, 2]");
    assert_eq!(
        h.sent_once("messages.updateDialogFiltersOrder"),
        json!({"_": "messages.updateDialogFiltersOrder", "order": [3, 2]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_folders_counts_peers() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(
            2,
            "Work",
            vec![input_peer(ALICE), input_peer(GROUP)],
        )]),
    );
    let out = h.call("list_folders", json!({})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["count"], 1);
    assert_eq!(v["folders"][0]["included_peers_count"], 2);
    assert_eq!(h.names(), ["messages.getDialogFilters"]);
}

// --- read tools -----------------------------------------------------------------------

/// Answers `channels.getParticipants` with `participants` on the first page only.
fn participants_page(h: &Harness, participants: Vec<Value>, users: Vec<Value>) {
    let count = participants.len();
    h.tg.on_fn("channels.getParticipants", move |req| {
        let first = req.params["offset"] == 0 && req.params["limit"] != 1;
        let (p, u) = if first {
            (participants.clone(), users.clone())
        } else {
            (vec![], vec![])
        };
        tg_client::testkit::Reply::tl(&json!({"_": "channels.channelParticipants",
            "count": count, "participants": p, "chats": [], "users": u}))
    });
}

fn basic_group_full() -> Value {
    json!({"_": "messages.chatFull",
        "full_chat": {"_": "chatFull", "id": GROUP, "about": "",
            "participants": {"_": "chatParticipants", "chat_id": GROUP, "version": 1,
                "participants": [
                    {"_": "chatParticipantCreator", "user_id": ME},
                    {"_": "chatParticipantAdmin", "user_id": ALICE, "inviter_id": ME, "date": 1},
                    {"_": "chatParticipant", "user_id": BOB, "inviter_id": ME, "date": 1}]},
            "notify_settings": {"_": "peerNotifySettings"}},
        "chats": [chat_json(GROUP)], "users": world_users()})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_admins_of_a_supergroup() {
    let h = Harness::new().await;
    participants_page(
        &h,
        vec![
            json!({"_": "channelParticipantCreator", "user_id": ME,
                "admin_rights": {"_": "chatAdminRights"}}),
            json!({"_": "channelParticipantAdmin", "user_id": ALICE, "promoted_by": ME,
                "date": 1, "admin_rights": {"_": "chatAdminRights", "ban_users": true}}),
        ],
        vec![user_json(ME), user_json(ALICE)],
    );
    let out = h.call("get_admins", json!({"chat_id": SG})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    let ids: Vec<i64> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [ME, ALICE]);
    let sent = h.sent("channels.getParticipants");
    assert!(
        sent.iter()
            .any(|r| r["filter"] == json!({"_": "channelParticipantsAdmins"})),
        "{sent:?}"
    );
    assert!(
        sent.iter()
            .all(|r| r["channel"] == input_channel(SUPERGROUP))
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_admins_of_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("messages.getFullChat", &basic_group_full());
    let out = h.call("get_admins", json!({"chat_id": GRP})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 2);
    assert_eq!(v["results"][1]["username"], "alice");
    assert_eq!(h.sent_once("messages.getFullChat")["chat_id"], GROUP);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_participants_of_a_basic_group() {
    let h = Harness::new().await;
    h.tg.on("messages.getFullChat", &basic_group_full());
    let out = h.call("get_participants", json!({"chat_id": GRP})).await;
    let text = out.ok();
    assert!(text.ends_with("Page 1 (showing 3 participants)"), "{text}");
    assert!(text.contains("\"Bob\""), "{text}");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_participants_pages_a_supergroup() {
    let h = Harness::new().await;
    participants_page(
        &h,
        vec![
            json!({"_": "channelParticipant", "user_id": ALICE, "date": 1}),
            json!({"_": "channelParticipant", "user_id": BOB, "date": 1}),
        ],
        vec![user_json(ALICE), user_json(BOB)],
    );
    let out = h
        .call("get_participants", json!({"chat_id": SG, "page_size": 1}))
        .await;
    let text = out.ok();
    assert!(text.contains("\"alice\""), "{text}");
    assert!(text.ends_with("more results available on page 2"), "{text}");
    let first = &h.sent("channels.getParticipants")[0];
    assert_eq!(first["channel"], input_channel(SUPERGROUP));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_participants_rejects_a_bad_page() {
    let h = Harness::new().await;
    let out = h
        .call("get_participants", json!({"chat_id": SG, "page": 0}))
        .await;
    assert!(
        out.err().contains("page must be at least 1"),
        "{}",
        out.text
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_banned_users_of_a_supergroup_and_a_basic_group() {
    let h = Harness::new().await;
    participants_page(
        &h,
        vec![
            json!({"_": "channelParticipantBanned", "peer": peer_user(BOB),
            "kicked_by": ME, "date": 1,
            "banned_rights": {"_": "chatBannedRights", "view_messages": true, "until_date": 0}}),
        ],
        vec![user_json(BOB)],
    );
    let out = h.call("get_banned_users", json!({"chat_id": SG})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"][0]["id"], BOB);
    assert!(
        h.sent("channels.getParticipants")
            .iter()
            .any(|r| r["filter"] == json!({"_": "channelParticipantsKicked", "q": ""}))
    );
    let out = h.call("get_banned_users", json!({"chat_id": GRP})).await;
    assert_eq!(out.ok(), "No banned users: a basic group has no ban list.");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_member_admin_status_of_an_admin() {
    let h = Harness::new().await;
    h.tg.on(
        "channels.getParticipant",
        &json!({"_": "channels.channelParticipant",
            "participant": {"_": "channelParticipantAdmin", "user_id": ALICE, "promoted_by": ME,
                "date": 1, "rank": "Mod",
                "admin_rights": {"_": "chatAdminRights", "ban_users": true}},
            "chats": [], "users": [user_json(ALICE)]}),
    );
    let out = h
        .call(
            "get_member_admin_status",
            json!({"chat_id": SG, "user_id": ALICE}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    let r = &v["results"][0];
    assert_eq!(r["role"], "admin");
    assert_eq!(r["rank"], "Mod");
    assert_eq!(r["admin_rights"]["ban_users"], true);
    assert_eq!(r["admin_rights"]["add_admins"], false);
    assert_eq!(
        h.sent_once("channels.getParticipant")["participant"],
        input_peer(ALICE)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_member_admin_status_of_a_non_member() {
    let h = Harness::new().await;
    h.tg.fail("channels.getParticipant", 400, "USER_NOT_PARTICIPANT");
    let out = h
        .call(
            "get_member_admin_status",
            json!({"chat_id": SG, "user_id": BOB}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"][0]["role"], "not-participant");
    let out = h
        .call(
            "get_member_admin_status",
            json!({"chat_id": GRP, "user_id": BOB}),
        )
        .await;
    assert!(
        out.err().contains("supports only supergroups"),
        "{}",
        out.text
    );
}

// --- shared folders, recommendations --------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn join_folder_invite_adds_its_chats() {
    let h = Harness::new().await;
    h.tg.on(
        "chatlists.checkChatlistInvite",
        &json!({"_": "chatlists.chatlistInvite",
            "title": {"_": "textWithEntities", "text": "Reading", "entities": []},
            "peers": [peer_channel(CHANNEL), peer_channel(SUPERGROUP)],
            "chats": [chat_json(CHANNEL), chat_json(SUPERGROUP)], "users": []}),
    );
    h.tg.on("chatlists.joinChatlistInvite", &empty_updates());
    let out = h
        .call(
            "join_folder_invite",
            json!({"link": "https://t.me/addlist/AbCd"}),
        )
        .await;
    assert_eq!(out.ok(), "Joined shared folder 'Reading': 2 chats added.");
    assert_eq!(h.sent_once("chatlists.checkChatlistInvite")["slug"], "AbCd");
    let req = h.sent_once("chatlists.joinChatlistInvite");
    assert_eq!(req["slug"], "AbCd");
    assert_eq!(
        req["peers"],
        json!([input_peer(CHANNEL), input_peer(SUPERGROUP)])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn join_folder_invite_rejects_a_bad_link() {
    let h = Harness::new().await;
    let out = h
        .call(
            "join_folder_invite",
            json!({"link": "https://example.com/x y"}),
        )
        .await;
    assert!(
        out.err().contains("not a valid shared folder"),
        "{}",
        out.text
    );
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn leave_shared_folder_and_its_chats() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![json!({"_": "dialogFilterChatlist", "id": 5,
            "title": {"_": "textWithEntities", "text": "Reading", "entities": []},
            "pinned_peers": [], "include_peers": [input_peer(CHANNEL)]})]),
    );
    h.tg.on(
        "chatlists.getLeaveChatlistSuggestions",
        &json!([peer_channel(CHANNEL)]),
    );
    h.tg.on("chatlists.leaveChatlist", &empty_updates());
    let out = h
        .call(
            "leave_shared_folder",
            json!({"folder_id": 5, "leave_chats": true}),
        )
        .await;
    assert_eq!(
        out.ok(),
        "Left shared folder 'Reading' (ID 5). Also left 1 of its chats."
    );
    assert_eq!(
        h.sent_once("chatlists.leaveChatlist"),
        json!({"_": "chatlists.leaveChatlist",
            "chatlist": {"_": "inputChatlistDialogFilter", "filter_id": 5},
            "peers": [input_peer(CHANNEL)]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn leave_shared_folder_refuses_a_plain_folder() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getDialogFilters",
        &filters(vec![folder(4, "Work", vec![])]),
    );
    let out = h.call("leave_shared_folder", json!({"folder_id": 4})).await;
    assert!(out.err().contains("is not a shared folder"), "{}", out.text);
    assert_eq!(h.sent("chatlists.leaveChatlist"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_similar_channels_for_a_channel() {
    let h = Harness::new().await;
    let mut other = chat_json(CHANNEL);
    other["id"] = json!(303);
    other["title"] = json!("Other news");
    other["participants_count"] = json!(42);
    h.tg.on(
        "channels.getChannelRecommendations",
        &json!({"_": "messages.chatsSlice", "count": 5, "chats": [other]}),
    );
    let out = h.call("get_similar_channels", json!({"chat_id": CH})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["channels"][0]["title"], "Other news");
    assert_eq!(v["channels"][0]["subscribers"], 42);
    assert_eq!(v["more_with_premium"], true);
    assert_eq!(
        h.sent_once("channels.getChannelRecommendations")["channel"],
        input_channel(CHANNEL)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_similar_channels_refuses_a_user() {
    let h = Harness::new().await;
    let out = h
        .call("get_similar_channels", json!({"chat_id": ALICE}))
        .await;
    assert!(
        out.err().contains("only suggested for channels"),
        "{}",
        out.text
    );
    assert_eq!(
        h.sent("channels.getChannelRecommendations"),
        Vec::<Value>::new()
    );
}
