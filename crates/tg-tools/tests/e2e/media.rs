//! Files, media, stories, profile, privacy, sessions and contacts.

use serde_json::{Value, json};
use tg_client::testkit::Reply;

use crate::harness::*;

/// A text document as Telegram describes it.
fn document_json(id: i64, size: i64) -> Value {
    json!({"_": "document", "id": id, "access_hash": id * 10, "file_reference": "ref",
        "date": 1, "mime_type": "text/plain", "size": size, "dc_id": 2,
        "attributes": [{"_": "documentAttributeFilename", "file_name": "note.txt"}]})
}

/// A message in Alice's chat carrying `document`.
fn document_message(id: i32, document: Value) -> Value {
    let mut m = message_json(id, &peer_user(ALICE), "");
    m["media"] = json!({"_": "messageMediaDocument", "document": document});
    m
}

/// Answers a send with the new message id, matched by the request's `random_id`.
fn sent_reply(id: i32, peer: Value) -> impl Fn(&tg_client::testkit::Request) -> Reply {
    move |req| {
        let random_id = req.params["random_id"].clone();
        let mut msg = message_json(id, &peer, "");
        msg["out"] = json!(true);
        Reply::tl(&updates_json(vec![
            json!({"_": "updateMessageID", "id": id, "random_id": random_id}),
            json!({"_": "updateNewMessage", "message": msg, "pts": 11, "pts_count": 1}),
        ]))
    }
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn download_media_saves_the_served_bytes() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![document_message(7, document_json(77, 5))]),
    );
    h.tg.on(
        "upload.getFile",
        &json!({"_": "upload.file", "type": {"_": "storage.fileUnknown"}, "mtime": 1,
            "bytes": "hello"}),
    );
    let path = files_root().join("dl-success.txt");
    let out = h
        .call(
            "download_media",
            json!({"chat_id": ALICE, "message_id": 7, "file_path": path.to_str().unwrap()}),
        )
        .await;
    assert!(out.ok().starts_with("Media downloaded to "), "{}", out.text);
    let get = h.sent("upload.getFile");
    assert_ne!(get, Vec::<Value>::new());
    assert_eq!(get[0]["location"]["_"], "inputDocumentFileLocation");
    assert_eq!(get[0]["location"]["id"], 77);
    assert_eq!(get[0]["location"]["access_hash"], 770);
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_file_uploads_and_sends_media() {
    let h = Harness::new().await;
    let path = files_root().join("send-me.txt");
    std::fs::write(&path, b"some text").unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on_fn("messages.sendMedia", sent_reply(42, peer_user(ALICE)));
    let out = h
        .call(
            "send_file",
            json!({"chat_id": ALICE, "file_path": path.to_str().unwrap(), "caption": "here"}),
        )
        .await;
    let text = out.ok();
    assert!(text.starts_with("File sent to chat 101 from "), "{text}");
    assert!(text.ends_with("MessageIDs: [42]"), "{text}");
    let part = h.sent_once("upload.saveFilePart");
    assert_eq!(part["file_part"], 0);
    assert_eq!(part["bytes"], hex(b"some text"));
    let send = h.sent_once("messages.sendMedia");
    assert_eq!(send["peer"], input_peer(ALICE));
    assert_eq!(send["message"], "here");
    assert_eq!(send["media"]["_"], "inputMediaUploadedDocument");
    assert_eq!(send["media"]["mime_type"], "text/plain");
    assert_eq!(send["media"]["file"]["id"], part["file_id"]);
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn download_media_refuses_to_replace_an_existing_file() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![document_message(7, document_json(77, 5))]),
    );
    h.tg.on(
        "upload.getFile",
        &json!({"_": "upload.file", "type": {"_": "storage.fileUnknown"}, "mtime": 1,
            "bytes": "hello"}),
    );
    let path = files_root().join("dl-existing.txt");
    std::fs::write(&path, b"old").unwrap();
    let out = h
        .call(
            "download_media",
            json!({"chat_id": ALICE, "message_id": 7, "file_path": path.to_str().unwrap()}),
        )
        .await;
    assert!(
        out.err().contains("already exists. Pass overwrite=true"),
        "{}",
        out.text
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    // Refused before anything was downloaded.
    assert!(h.sent("upload.getFile").is_empty(), "{:?}", h.names());
    // With overwrite the file is replaced.
    let out = h
        .call(
            "download_media",
            json!({"chat_id": ALICE, "message_id": 7, "file_path": path.to_str().unwrap(),
                "overwrite": true}),
        )
        .await;
    out.ok();
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_file_outside_the_allowed_roots_is_refused() {
    let h = Harness::new().await;
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(outside.path(), b"secret").unwrap();
    let out = h
        .call(
            "send_file",
            json!({"chat_id": ALICE, "file_path": outside.path().to_str().unwrap()}),
        )
        .await;
    out.err();
    h.assert_no_writes();
}

fn authorizations() -> Value {
    let session = |hash: i64, current: bool, app: &str| {
        json!({"_": "authorization", "current": current, "hash": hash,
            "device_model": "MacBook Pro", "platform": "macOS", "system_version": "15",
            "api_id": 1, "app_name": app, "app_version": "5.9", "date_created": 1,
            "date_active": 2, "ip": "203.0.113.5", "country": "NL", "region": "NH"})
    };
    json!({"_": "account.authorizations", "authorization_ttl_days": 180,
        "authorizations": [session(555, true, "This server"), session(777, false, "Telegram Desktop")]})
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn terminate_session_ends_another_session() {
    let h = Harness::new().await;
    h.tg.on("account.getAuthorizations", &authorizations());
    h.tg.on("account.resetAuthorization", &json!(true));
    let out = h.call("terminate_session", json!({"hash": "777"})).await;
    assert_eq!(
        out.ok(),
        "Session 777 (Telegram Desktop 5.9 on MacBook Pro) terminated."
    );
    assert_eq!(
        h.sent_once("account.resetAuthorization"),
        json!({"_": "account.resetAuthorization", "hash": 777})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn terminate_session_refuses_the_current_one() {
    let h = Harness::new().await;
    h.tg.on("account.getAuthorizations", &authorizations());
    let out = h.call("terminate_session", json!({"hash": 555})).await;
    assert!(
        out.err().contains("the session this server uses"),
        "{}",
        out.text
    );
    let out = h.call("terminate_session", json!({"hash": 0})).await;
    assert!(
        out.err().contains("the session this server uses"),
        "{}",
        out.text
    );
    let out = h.call("terminate_session", json!({"hash": 999})).await;
    assert!(
        out.err().contains("No session with hash 999"),
        "{}",
        out.text
    );
    assert_eq!(h.sent("account.resetAuthorization"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_sessions_shows_the_current_session_first() {
    let h = Harness::new().await;
    h.tg.on("account.getAuthorizations", &authorizations());
    let out = h.call("list_sessions", json!({})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["count"], 2);
    assert_eq!(v["sessions"][0]["hash"], "555");
    h.sent_once("account.getAuthorizations");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_privacy_settings_sends_the_merged_rules() {
    let h = Harness::new().await;
    let rules = json!({"_": "account.privacyRules", "rules": [], "chats": [], "users": []});
    h.tg.on("account.getPrivacy", &rules);
    h.tg.on("account.setPrivacy", &rules);
    let out = h
        .call(
            "set_privacy_settings",
            json!({"key": "phone_number", "rule": "nobody", "allow_users": [ALICE]}),
        )
        .await;
    assert_eq!(
        out.ok(),
        "Privacy settings for phone_number updated successfully."
    );
    assert_eq!(
        h.sent_once("account.getPrivacy")["key"],
        json!({"_": "inputPrivacyKeyPhoneNumber"})
    );
    let set = h.sent_once("account.setPrivacy");
    assert_eq!(set["key"], json!({"_": "inputPrivacyKeyPhoneNumber"}));
    let rules = set["rules"].as_array().unwrap();
    assert!(
        rules.contains(&json!({"_": "inputPrivacyValueAllowUsers", "users": [input_user(ALICE)]})),
        "{rules:?}"
    );
    assert!(
        rules.contains(&json!({"_": "inputPrivacyValueDisallowAll"})),
        "{rules:?}"
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_privacy_settings_rejects_an_unknown_key() {
    let h = Harness::new().await;
    let out = h
        .call(
            "set_privacy_settings",
            json!({"key": "shoe_size", "rule": "nobody"}),
        )
        .await;
    out.err();
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_stories_reports_what_was_deleted() {
    let h = Harness::new().await;
    h.tg.on("stories.deleteStories", &json!([5]));
    let out = h.call("delete_stories", json!({"story_ids": [5, 6]})).await;
    let text = out.ok();
    assert!(text.contains(": [5]."), "{text}");
    assert!(
        text.contains("Not deleted (not found or not yours): [6]."),
        "{text}"
    );
    assert_eq!(
        h.sent_once("stories.deleteStories"),
        json!({"_": "stories.deleteStories", "peer": {"_": "inputPeerSelf"}, "id": [5, 6]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn post_story_uploads_and_sends_the_story() {
    let h = Harness::new().await;
    let path = files_root().join("story.jpg");
    std::fs::write(&path, b"\xff\xd8\xff\xe0 not really a jpeg").unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on_fn("stories.sendStory", |req| {
        Reply::tl(&updates_json(vec![json!({"_": "updateStoryID", "id": 9,
            "random_id": req.params["random_id"].clone()})]))
    });
    let out = h
        .call(
            "post_story",
            json!({"file_path": path.to_str().unwrap(), "caption": "hello", "privacy": "contacts"}),
        )
        .await;
    let text = out.ok();
    assert!(text.starts_with("Story 9 posted to "), "{text}");
    assert!(text.ends_with("StoryID: 9"), "{text}");
    let send = h.sent_once("stories.sendStory");
    assert_eq!(send["peer"], json!({"_": "inputPeerSelf"}));
    assert_eq!(send["caption"], "hello");
    assert_eq!(send["media"]["_"], "inputMediaUploadedPhoto");
    assert_eq!(
        send["privacy_rules"],
        json!([{"_": "inputPrivacyValueAllowContacts"}])
    );
}

/// A `Vector<long>` answer (JSON numbers encode as `int`).
fn longs(values: &[i64]) -> Reply {
    let mut b = 0x1cb5_c415_u32.to_le_bytes().to_vec();
    b.extend_from_slice(&u32::try_from(values.len()).unwrap().to_le_bytes());
    for v in values {
        b.extend_from_slice(&v.to_le_bytes());
    }
    Reply::Ok(b)
}

fn sent_updates() -> Value {
    updates_json(vec![])
}

// --- profile -----------------------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn update_profile_sends_names_and_birthday() {
    let h = Harness::new().await;
    h.tg.on("account.updateProfile", &user_json(ME));
    h.tg.on("account.updateBirthday", &json!(true));
    let out = h
        .call(
            "update_profile",
            json!({"first_name": "New", "about": "Bio", "birthday": "1990-05-17"}),
        )
        .await;
    assert_eq!(out.ok(), "Profile updated.");
    assert_eq!(
        h.sent_once("account.updateProfile"),
        json!({"_": "account.updateProfile", "first_name": "New", "about": "Bio"})
    );
    assert_eq!(
        h.sent_once("account.updateBirthday")["birthday"],
        json!({"_": "birthday", "day": 17, "month": 5, "year": 1990})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn update_profile_rejects_a_bad_birthday() {
    let h = Harness::new().await;
    let out = h
        .call(
            "update_profile",
            json!({"first_name": "New", "birthday": "1990-02-31"}),
        )
        .await;
    assert!(out.err().contains("Invalid birthday"), "{}", out.text);
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_profile_photo_deletes_the_current_photo() {
    let h = Harness::new().await;
    h.tg.on(
        "photos.getUserPhotos",
        &json!({"_": "photos.photos", "photos": [{"_": "photo", "id": 55, "access_hash": 5,
            "file_reference": "r", "date": 1, "sizes": [], "dc_id": 2}], "users": []}),
    );
    h.tg.on_fn("photos.deletePhotos", |_| longs(&[55]));
    let out = h.call("delete_profile_photo", json!({})).await;
    assert_eq!(out.ok(), "Profile photo deleted.");
    let get = h.sent_once("photos.getUserPhotos");
    assert_eq!(get["user_id"], json!({"_": "inputUserSelf"}));
    assert_eq!(
        h.sent_once("photos.deletePhotos")["id"],
        json!([{"_": "inputPhoto", "id": 55, "access_hash": 5, "file_reference": hex(b"r")}])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_profile_photo_with_an_unknown_id_deletes_nothing() {
    let h = Harness::new().await;
    h.tg.on(
        "photos.getUserPhotos",
        &json!({"_": "photos.photos", "photos": [], "users": []}),
    );
    let out = h
        .call("delete_profile_photo", json!({"photo_id": 99}))
        .await;
    assert_eq!(out.err(), "Error: No profile photo with id 99.");
    assert_eq!(h.sent("photos.deletePhotos"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_profile_photo_uploads_the_file() {
    let h = Harness::new().await;
    let path = files_root().join("avatar.jpg");
    std::fs::write(&path, b"jpeg bytes").unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on(
        "photos.uploadProfilePhoto",
        &json!({"_": "photos.photo", "photo": {"_": "photoEmpty", "id": 1}, "users": []}),
    );
    let out = h
        .call(
            "set_profile_photo",
            json!({"file_path": path.to_str().unwrap()}),
        )
        .await;
    assert!(
        out.ok().starts_with("Profile photo updated from "),
        "{}",
        out.text
    );
    let part = h.sent_once("upload.saveFilePart");
    assert_eq!(part["bytes"], hex(b"jpeg bytes"));
    let up = h.sent_once("photos.uploadProfilePhoto");
    assert_eq!(up["file"]["_"], "inputFile");
    assert_eq!(up["file"]["id"], part["file_id"]);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_username_updates_and_checks() {
    let h = Harness::new().await;
    h.tg.on("account.updateUsername", &user_json(ME));
    h.tg.on("account.checkUsername", &json!(true));
    let out = h
        .call("set_username", json!({"username": "@new_name"}))
        .await;
    assert_eq!(out.ok(), "Your username set to @new_name.");
    assert_eq!(
        h.sent_once("account.updateUsername"),
        json!({"_": "account.updateUsername", "username": "new_name"})
    );
    let out = h
        .call(
            "set_username",
            json!({"username": "other_name", "check_only": true}),
        )
        .await;
    assert_eq!(out.ok(), "@other_name is available.");
    assert_eq!(
        h.sent_once("account.checkUsername")["username"],
        "other_name"
    );
    assert_eq!(h.sent("account.updateUsername").len(), 1);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_username_reports_a_taken_name() {
    let h = Harness::new().await;
    h.tg.fail("account.updateUsername", 400, "USERNAME_OCCUPIED");
    let out = h
        .call("set_username", json!({"username": "taken_name"}))
        .await;
    assert_eq!(out.err(), "Error: @taken_name is already taken.");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn set_bot_commands_is_refused_for_a_user_account() {
    let h = Harness::new().await;
    let out = h
        .call(
            "set_bot_commands",
            json!({"bot_username": "some_bot",
                "commands": [{"command": "start", "description": "Start"}]}),
        )
        .await;
    assert!(
        out.err().contains("only be used by bot accounts"),
        "{}",
        out.text
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_me_describes_the_account() {
    let h = Harness::new().await;
    let out = h.call("get_me", json!({})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["id"], ME);
    assert_eq!(
        h.sent_once("users.getUsers")["id"],
        json!([{"_": "inputUserSelf"}])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_privacy_settings_reads_one_key() {
    let h = Harness::new().await;
    h.tg.on(
        "account.getPrivacy",
        &json!({"_": "account.privacyRules", "rules": [{"_": "privacyValueAllowContacts"}],
            "chats": [], "users": []}),
    );
    let out = h
        .call("get_privacy_settings", json!({"key": "phone_number"}))
        .await;
    let text = out.ok();
    assert!(text.to_lowercase().contains("contacts"), "{text}");
    assert_eq!(
        h.sent_once("account.getPrivacy")["key"],
        json!({"_": "inputPrivacyKeyPhoneNumber"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_full_user_shows_the_bio() {
    let h = Harness::new().await;
    h.tg.on(
        "users.getFullUser",
        &json!({"_": "users.userFull", "full_user": {"_": "userFull", "id": ALICE,
            "about": "Hello there", "common_chats_count": 2}, "chats": [],
            "users": [user_json(ALICE)]}),
    );
    let out = h.call("get_full_user", json!({"username": "alice"})).await;
    assert!(out.ok().contains("Hello there"), "{}", out.text);
    assert_eq!(h.sent_once("users.getFullUser")["id"], input_user(ALICE));
}

// --- contacts ----------------------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn add_contact_by_username() {
    let h = Harness::new().await;
    // The answer carries other users before the one the peer names.
    h.tg.on(
        "contacts.resolveUsername",
        &json!({"_": "contacts.resolvedPeer", "peer": peer_user(ALICE),
            "users": world_users(), "chats": []}),
    );
    h.tg.on("contacts.addContact", &sent_updates());
    let out = h
        .call(
            "add_contact",
            json!({"username": "@alice", "first_name": "Alice", "last_name": "S"}),
        )
        .await;
    assert!(
        out.ok()
            .starts_with("Contact Alice S (@alice) added successfully"),
        "{}",
        out.text
    );
    let add = h.sent_once("contacts.addContact");
    assert_eq!(add["id"], input_user(ALICE));
    assert_eq!(add["first_name"], "Alice");
    assert_eq!(add["last_name"], "S");
    assert_eq!(add["phone"], "");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn add_contact_refuses_a_username_of_a_channel() {
    let h = Harness::new().await;
    h.tg.on(
        "contacts.resolveUsername",
        &json!({"_": "contacts.resolvedPeer", "peer": peer_channel(CHANNEL),
            "users": world_users(), "chats": world_chats()}),
    );
    let out = h
        .call(
            "add_contact",
            json!({"username": "channel", "first_name": "C"}),
        )
        .await;
    assert_eq!(out.err(), "Error: Resolved entity is not a user.");
    assert!(h.sent("contacts.addContact").is_empty(), "{:?}", h.names());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn add_contact_by_phone_imports_it() {
    let h = Harness::new().await;
    h.tg.on(
        "contacts.importContacts",
        &json!({"_": "contacts.importedContacts", "imported": [{"_": "importedContact",
            "user_id": 103, "client_id": 0}], "popular_invites": [], "retry_contacts": [],
            "users": []}),
    );
    let out = h
        .call(
            "add_contact",
            json!({"phone": "+15550001111", "first_name": "Carol", "last_name": "C"}),
        )
        .await;
    assert_eq!(out.ok(), "Contact Carol C added successfully.");
    assert_eq!(
        h.sent_once("contacts.importContacts")["contacts"],
        json!([{"_": "inputPhoneContact", "client_id": 0, "phone": "+15550001111",
            "first_name": "Carol", "last_name": "C"}])
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn add_contact_needs_a_phone_or_username() {
    let h = Harness::new().await;
    let out = h.call("add_contact", json!({"first_name": "Nobody"})).await;
    assert_eq!(
        out.err(),
        "Error: Either phone or username must be provided."
    );
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn delete_block_and_unblock_a_user() {
    let h = Harness::new().await;
    h.tg.on("contacts.deleteContacts", &sent_updates());
    h.tg.on("contacts.block", &json!(true));
    h.tg.on("contacts.unblock", &json!(true));
    let out = h.call("delete_contact", json!({"user_id": ALICE})).await;
    assert_eq!(out.ok(), "Contact with user ID 101 deleted.");
    assert_eq!(
        h.sent_once("contacts.deleteContacts")["id"],
        json!([input_user(ALICE)])
    );
    let out = h.call("block_user", json!({"user_id": BOB})).await;
    assert_eq!(out.ok(), "User 102 blocked.");
    assert_eq!(h.sent_once("contacts.block")["id"], input_peer(BOB));
    let out = h.call("unblock_user", json!({"user_id": BOB})).await;
    assert_eq!(out.ok(), "User 102 unblocked.");
    assert_eq!(h.sent_once("contacts.unblock")["id"], input_peer(BOB));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn import_contacts_sends_every_contact() {
    let h = Harness::new().await;
    h.tg.on(
        "contacts.importContacts",
        &json!({"_": "contacts.importedContacts", "imported": [
            {"_": "importedContact", "user_id": 103, "client_id": 0},
            {"_": "importedContact", "user_id": 104, "client_id": 1}],
            "popular_invites": [], "retry_contacts": [], "users": []}),
    );
    let out = h
        .call(
            "import_contacts",
            json!({"contacts": [{"phone": "+15550001111", "first_name": "Carol"},
                {"phone": "+15550002222", "first_name": "Dan", "last_name": "D"}]}),
        )
        .await;
    assert_eq!(out.ok(), "Imported 2 contacts.");
    let sent = h.sent_once("contacts.importContacts");
    assert_eq!(sent["contacts"][1]["client_id"], 1);
    assert_eq!(sent["contacts"][1]["phone"], "+15550002222");
    assert_eq!(sent["contacts"][1]["last_name"], "D");
    assert_eq!(sent["contacts"][0]["last_name"], "");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn import_contacts_refuses_an_incomplete_contact() {
    let h = Harness::new().await;
    let out = h
        .call(
            "import_contacts",
            json!({"contacts": [{"phone": "+15550001111"}]}),
        )
        .await;
    assert!(out.err().contains("nothing was imported"), "{}", out.text);
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_contact_sends_a_contact_card() {
    let h = Harness::new().await;
    h.tg.on_fn("messages.sendMedia", sent_reply(43, peer_user(ALICE)));
    let out = h
        .call(
            "send_contact",
            json!({"chat_id": ALICE, "phone_number": "+15550001111", "first_name": "Carol"}),
        )
        .await;
    assert!(
        out.ok().starts_with("Contact sent to chat 101."),
        "{}",
        out.text
    );
    let send = h.sent_once("messages.sendMedia");
    assert_eq!(send["peer"], input_peer(ALICE));
    assert_eq!(
        send["media"],
        json!({"_": "inputMediaContact", "phone_number": "+15550001111",
            "first_name": "Carol", "last_name": "", "vcard": ""})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn contact_aliases_are_saved_listed_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("aliases.json");
    let h = Harness::with_env(&[("TELEGRAM_ALIASES_FILE", file.to_str().unwrap())]).await;
    let out = h
        .call(
            "set_contact_alias",
            json!({"alias": "Best friend", "chat_id": "alice"}),
        )
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["results"]["saved"], true, "{}", out.text);
    assert_eq!(v["results"]["resolved"]["id"], ALICE);
    let stored = std::fs::read_to_string(&file).unwrap();
    assert!(stored.contains("101"), "{stored}");
    let out = h.call("list_contact_aliases", json!({})).await;
    assert!(out.ok().contains("best friend"), "{}", out.text);
    let out = h
        .call("delete_contact_alias", json!({"alias": "Best friend"}))
        .await;
    assert_eq!(out.ok(), "Alias 'Best friend' deleted.");
    let out = h.call("list_contact_aliases", json!({})).await;
    assert_eq!(out.ok(), "No aliases saved.");
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn list_contacts_and_blocked_users() {
    let h = Harness::new().await;
    h.tg.on(
        "contacts.getContacts",
        &json!({"_": "contacts.contacts", "contacts": [{"_": "contact", "user_id": ALICE,
            "mutual": true}], "saved_count": 0, "users": [user_json(ALICE)]}),
    );
    h.tg.on(
        "contacts.getBlocked",
        &json!({"_": "contacts.blocked", "blocked": [{"_": "peerBlocked",
            "peer_id": peer_user(BOB), "date": 1}], "chats": [], "users": [user_json(BOB)]}),
    );
    let out = h.call("list_contacts", json!({})).await;
    assert!(out.ok().contains("Alice"), "{}", out.text);
    h.sent_once("contacts.getContacts");
    let out = h.call("get_blocked_users", json!({})).await;
    assert!(out.ok().contains("102"), "{}", out.text);
    h.sent_once("contacts.getBlocked");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn export_contacts_lists_every_contact() {
    let h = Harness::new().await;
    h.tg.on(
        "contacts.getContacts",
        &json!({"_": "contacts.contacts", "contacts": [
                {"_": "contact", "user_id": ALICE, "mutual": true},
                {"_": "contact", "user_id": BOB, "mutual": false}],
            "saved_count": 0, "users": [user_json(ALICE), user_json(BOB)]}),
    );
    let out = h.call("export_contacts", json!({})).await;
    let list: Value = serde_json::from_str(out.ok()).unwrap();
    let ids: Vec<i64> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [ALICE, BOB]);
    assert_eq!(
        h.sent_once("contacts.getContacts"),
        json!({"_": "contacts.getContacts", "hash": 0})
    );
}

// --- stories -----------------------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_story_changes_the_caption() {
    let h = Harness::new().await;
    h.tg.on("stories.editStory", &sent_updates());
    let out = h
        .call("edit_story", json!({"story_id": 3, "caption": "new words"}))
        .await;
    let text = out.ok();
    assert!(text.starts_with("Story 3 of "), "{text}");
    assert!(text.ends_with("updated: caption."), "{text}");
    let edit = h.sent_once("stories.editStory");
    assert_eq!(edit["peer"], json!({"_": "inputPeerSelf"}));
    assert_eq!(edit["id"], 3);
    assert_eq!(edit["caption"], "new words");
    assert!(edit["media"].is_null());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_story_needs_something_to_change() {
    let h = Harness::new().await;
    let out = h.call("edit_story", json!({"story_id": 3})).await;
    assert!(out.err().contains("nothing to change"), "{}", out.text);
    h.assert_nothing_sent();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn pin_stories_keeps_them_on_the_profile() {
    let h = Harness::new().await;
    h.tg.on("stories.togglePinned", &json!([1]));
    let out = h
        .call("pin_stories", json!({"story_ids": [1, 2], "pinned": true}))
        .await;
    let text = out.ok();
    assert!(text.contains("[1]"), "{text}");
    assert!(
        text.contains("Unchanged (already so, not found or not yours): [2]."),
        "{text}"
    );
    assert_eq!(
        h.sent_once("stories.togglePinned"),
        json!({"_": "stories.togglePinned", "peer": {"_": "inputPeerSelf"}, "id": [1, 2],
            "pinned": true})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn react_to_story_sends_the_reaction() {
    let h = Harness::new().await;
    h.tg.on("stories.sendReaction", &sent_updates());
    let out = h
        .call(
            "react_to_story",
            json!({"peer": ALICE, "story_id": 4, "emoji": "👍"}),
        )
        .await;
    assert!(
        out.ok().starts_with("Reaction '👍' sent to story 4 of "),
        "{}",
        out.text
    );
    let sent = h.sent_once("stories.sendReaction");
    assert_eq!(sent["peer"], input_peer(ALICE));
    assert_eq!(sent["story_id"], 4);
    assert_eq!(
        sent["reaction"],
        json!({"_": "reactionEmoji", "emoticon": "👍"})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn mark_stories_read_sends_the_max_id() {
    let h = Harness::new().await;
    h.tg.on("stories.readStories", &json!([3, 4]));
    let out = h
        .call("mark_stories_read", json!({"peer": ALICE, "max_id": 4}))
        .await;
    let text = out.ok();
    assert!(text.contains("up to 4 marked as seen"), "{text}");
    assert_eq!(
        h.sent_once("stories.readStories"),
        json!({"_": "stories.readStories", "peer": input_peer(ALICE), "max_id": 4})
    );
}

// --- media -------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_voice_sends_a_voice_note() {
    let h = Harness::new().await;
    let path = files_root().join("note.ogg");
    std::fs::write(&path, b"OggS voice").unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on_fn("messages.sendMedia", sent_reply(44, peer_user(ALICE)));
    let out = h
        .call(
            "send_voice",
            json!({"chat_id": ALICE, "file_path": path.to_str().unwrap()}),
        )
        .await;
    let text = out.ok();
    assert!(
        text.starts_with("Voice message sent to chat 101 from "),
        "{text}"
    );
    let send = h.sent_once("messages.sendMedia");
    assert_eq!(send["media"]["_"], "inputMediaUploadedDocument");
    let attrs = send["media"]["attributes"].as_array().unwrap();
    assert!(
        attrs
            .iter()
            .any(|a| a["_"] == "documentAttributeAudio" && a["voice"] == true),
        "{attrs:?}"
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_voice_needs_an_ogg_file() {
    let h = Harness::new().await;
    let path = files_root().join("song.mp3");
    std::fs::write(&path, b"ID3").unwrap();
    let out = h
        .call(
            "send_voice",
            json!({"chat_id": ALICE, "file_path": path.to_str().unwrap()}),
        )
        .await;
    assert_eq!(
        out.err(),
        "File extension is not allowed for send_voice. Allowed: .ogg, .opus."
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_sticker_uploads_the_file() {
    let h = Harness::new().await;
    let path = files_root().join("sticker.webp");
    std::fs::write(&path, b"RIFF webp").unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on_fn("messages.sendMedia", sent_reply(45, peer_user(ALICE)));
    let out = h
        .call(
            "send_sticker",
            json!({"chat_id": ALICE, "file_path": path.to_str().unwrap()}),
        )
        .await;
    assert!(
        out.ok().starts_with("Sticker sent to chat 101 from "),
        "{}",
        out.text
    );
    assert_eq!(h.sent_once("messages.sendMedia")["peer"], input_peer(ALICE));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn upload_file_reports_the_uploaded_file() {
    let h = Harness::new().await;
    let path = files_root().join("upload-me.txt");
    std::fs::write(&path, b"12345").unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    let out = h
        .call("upload_file", json!({"file_path": path.to_str().unwrap()}))
        .await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["name"], "upload-me.txt");
    assert_eq!(v["size"], 5);
    assert_eq!(h.sent_once("upload.saveFilePart")["bytes"], hex(b"12345"));
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_media_info_describes_a_document() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![document_message(7, document_json(77, 5))]),
    );
    let out = h
        .call("get_media_info", json!({"chat_id": ALICE, "message_id": 7}))
        .await;
    assert!(out.ok().contains("note.txt"), "{}", out.text);
    assert_eq!(h.sent_once("messages.getMessages")["id"][0]["id"], 7);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_album_uploads_every_file_and_sends_one_group() {
    let h = Harness::new().await;
    let a = files_root().join("album-a.txt");
    let b = files_root().join("album-b.txt");
    std::fs::write(&a, b"first").unwrap();
    std::fs::write(&b, b"second").unwrap();
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on(
        "messages.uploadMedia",
        &json!({"_": "messageMediaDocument", "document": document_json(78, 5)}),
    );
    h.tg.on_fn("messages.sendMultiMedia", |req| {
        let mut updates = Vec::new();
        for (i, m) in req.params["multi_media"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            let id = 50 + i32::try_from(i).unwrap();
            updates.push(json!({"_": "updateMessageID", "id": id,
                "random_id": m["random_id"].clone()}));
            updates.push(json!({"_": "updateNewMessage",
                "message": message_json(id, &peer_user(ALICE), ""), "pts": 11, "pts_count": 1}));
        }
        Reply::tl(&updates_json(updates))
    });
    let out = h
        .call(
            "send_album",
            json!({"chat_id": ALICE, "caption": "two files",
                "file_paths": [a.to_str().unwrap(), b.to_str().unwrap()]}),
        )
        .await;
    let text = out.ok();
    assert!(
        text.starts_with("Album sent to chat 101 with 2 files."),
        "{text}"
    );
    assert!(
        text.ends_with("MessageIDs: [50,51]") || text.ends_with("MessageIDs: [50, 51]"),
        "{text}"
    );
    assert_eq!(h.sent("upload.saveFilePart").len(), 2);
    assert_eq!(h.sent("messages.uploadMedia").len(), 2);
    let send = h.sent_once("messages.sendMultiMedia");
    assert_eq!(send["peer"], input_peer(ALICE));
    let items = send["multi_media"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["message"], "two files");
    assert_eq!(items[1]["message"], "");
    assert_eq!(items[0]["media"]["_"], "inputMediaDocument");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_album_needs_at_least_two_files() {
    let h = Harness::new().await;
    let a = files_root().join("album-single.txt");
    std::fs::write(&a, b"only").unwrap();
    let out = h
        .call(
            "send_album",
            json!({"chat_id": ALICE, "file_paths": [a.to_str().unwrap()]}),
        )
        .await;
    assert_eq!(
        out.err(),
        "Error: Albums must contain between 2 and 10 files."
    );
    h.assert_no_writes();
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn edit_message_media_replaces_the_file() {
    let h = Harness::new().await;
    let path = files_root().join("replacement.txt");
    std::fs::write(&path, b"new content").unwrap();
    h.tg.on(
        "messages.getMessages",
        &messages_json(vec![message_json(7, &peer_user(ALICE), "old caption")]),
    );
    h.tg.on("upload.saveFilePart", &json!(true));
    h.tg.on("messages.editMessage", &sent_updates());
    let out = h
        .call(
            "edit_message_media",
            json!({"chat_id": ALICE, "message_id": 7, "file_path": path.to_str().unwrap()}),
        )
        .await;
    assert_eq!(out.ok(), "Media in message 7 replaced.");
    let edit = h.sent_once("messages.editMessage");
    assert_eq!(edit["peer"], input_peer(ALICE));
    assert_eq!(edit["id"], 7);
    // Without a new caption the old text stays.
    assert_eq!(edit["message"], "old caption");
    assert_eq!(edit["media"]["_"], "inputMediaUploadedDocument");
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_gif_with_an_unknown_id_sends_nothing() {
    let h = Harness::new().await;
    h.tg.on(
        "messages.getSavedGifs",
        &json!({"_": "messages.savedGifs", "hash": 0, "gifs": []}),
    );
    let out = h
        .call("send_gif", json!({"chat_id": ALICE, "gif_id": 12345}))
        .await;
    assert!(
        out.err().contains("GIF 12345 is unknown to this session"),
        "{}",
        out.text
    );
    assert_eq!(h.sent("messages.sendMedia"), Vec::<Value>::new());
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_user_photos_lists_photos() {
    let h = Harness::new().await;
    h.tg.on(
        "photos.getUserPhotos",
        &json!({"_": "photos.photos", "photos": [{"_": "photo", "id": 55, "access_hash": 5,
            "file_reference": "r", "date": 1, "sizes": [], "dc_id": 2}], "users": []}),
    );
    let out = h.call("get_user_photos", json!({"user_id": ALICE})).await;
    assert!(out.ok().contains("55"), "{}", out.text);
    assert_eq!(
        h.sent_once("photos.getUserPhotos")["user_id"],
        input_user(ALICE)
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn send_gif_sends_a_saved_gif() {
    let h = Harness::new().await;
    let mut gif = document_json(8080, 100);
    gif["mime_type"] = json!("video/mp4");
    h.tg.on(
        "messages.getSavedGifs",
        &json!({"_": "messages.savedGifs", "hash": 0, "gifs": [gif]}),
    );
    h.tg.on_fn("messages.sendMedia", sent_reply(46, peer_user(ALICE)));
    let out = h
        .call("send_gif", json!({"chat_id": ALICE, "gif_id": 8080}))
        .await;
    assert!(
        out.ok().starts_with("GIF sent to chat 101."),
        "{}",
        out.text
    );
    let send = h.sent_once("messages.sendMedia");
    assert_eq!(send["media"]["_"], "inputMediaDocument");
    assert_eq!(send["media"]["id"]["id"], 8080);
    assert_eq!(send["media"]["id"]["access_hash"], 80800);
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn get_story_reports_found_and_missing_ids() {
    let h = Harness::new().await;
    h.tg.on(
        "stories.getStoriesByID",
        &json!({"_": "stories.stories", "count": 1, "stories": [{"_": "storyItem", "id": 3,
            "date": 1_700_000_000, "expire_date": 1_700_086_400, "caption": "sunset"}],
            "chats": [], "users": []}),
    );
    let out = h.call("get_story", json!({"story_ids": [3, 4]})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["missing"], json!([4]), "{v}");
    assert!(out.text.contains("sunset"), "{}", out.text);
    assert_eq!(
        h.sent_once("stories.getStoriesByID"),
        json!({"_": "stories.getStoriesByID", "peer": {"_": "inputPeerSelf"}, "id": [3, 4]})
    );
}

#[tokio::test]
#[ignore = "run by the sandbox test"]
async fn contact_lookups() {
    let h = Harness::new().await;
    h.tg.on(
        "contacts.search",
        &json!({"_": "contacts.found", "my_results": [peer_user(ALICE)], "results": [],
            "chats": [], "users": [user_json(ALICE)]}),
    );
    h.tg.on("contacts.getContactIDs", &json!([ALICE]));
    h.tg.on(
        "contacts.getBirthdays",
        &json!({"_": "contacts.contactBirthdays", "contacts": [{"_": "contactBirthday",
            "contact_id": ALICE, "birthday": {"_": "birthday", "day": 1, "month": 2}}],
            "users": [user_json(ALICE)]}),
    );
    let out = h.call("search_contacts", json!({"query": "ali"})).await;
    assert!(out.ok().contains("Alice"), "{}", out.text);
    let search = h.sent_once("contacts.search");
    assert_eq!(search["q"], "ali");
    let out = h.call("get_contact_ids", json!({})).await;
    assert_eq!(out.ok(), "Contact IDs: 101");
    h.sent_once("contacts.getContactIDs");
    let out = h.call("get_contact_birthdays", json!({})).await;
    let v: Value = serde_json::from_str(out.ok()).unwrap();
    assert_eq!(v["count"], 1, "{v}");
    h.sent_once("contacts.getBirthdays");
}
