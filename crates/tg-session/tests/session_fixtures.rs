//! Tests against recorded session strings and `.session` files (`fixtures/sessions`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::arithmetic_side_effects,
    missing_docs
)]

use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde_json::Value;
use tg_session::{
    AuthKey, InputPeerRef, PeerKey, SentFileKey, SentFileKind, SessionData, SqliteSessionFile,
    Store, StringSession, StringSessionError,
};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sessions")
}

fn load_json(name: &str) -> Value {
    let raw = std::fs::read_to_string(fixtures_dir().join(name)).unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// Integers above i64 are written as `{"$int": "..."}`.
fn int(v: &Value) -> i128 {
    if let Some(i) = v.as_i64() {
        return i128::from(i);
    }
    if let Some(u) = v.as_u64() {
        return i128::from(u);
    }
    v["$int"].as_str().unwrap().parse().unwrap()
}

fn opt_int(v: &Value) -> Option<i128> {
    (!v.is_null()).then(|| int(v))
}

fn bytes(v: &Value) -> Vec<u8> {
    hex::decode(v["$bytes"].as_str().unwrap()).unwrap()
}

fn opt_str(v: &Value) -> Option<&str> {
    v.as_str()
}

fn key_id(key: &AuthKey) -> u64 {
    u64::from_le_bytes(key.key_id())
}

fn aux_hash(key: &AuthKey) -> u64 {
    u64::from_le_bytes(key.aux_hash())
}

#[test]
fn string_sessions_match_fixtures() {
    let fixture = load_json("string_sessions.json");
    let sessions = fixture["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 9);
    for case in sessions {
        let name = case["name"].as_str().unwrap();
        let string = case["string"].as_str().unwrap();
        let loaded = &case["loaded"];
        assert_eq!(
            string.len() as u64,
            case["string_len"].as_u64().unwrap(),
            "{name}"
        );

        // Decode.
        let s = StringSession::decode(string).unwrap();
        assert_eq!(i128::from(s.dc_id), int(&loaded["dc_id"]), "{name}");
        assert_eq!(
            s.addr.to_string(),
            loaded["server_address"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(i128::from(s.port), int(&loaded["port"]), "{name}");
        let key = s.auth_key.as_ref().unwrap();
        assert_eq!(
            hex::encode(key.as_bytes()),
            loaded["auth_key_hex"].as_str().unwrap()
        );
        assert_eq!(
            i128::from(key_id(key)),
            int(&loaded["auth_key_id"]),
            "{name}"
        );
        assert_eq!(
            i128::from(aux_hash(key)),
            int(&loaded["auth_key_aux_hash"]),
            "{name}"
        );

        // The packed payload has the documented layout.
        let raw = base64::engine::general_purpose::URL_SAFE
            .decode(&string[1..])
            .unwrap();
        assert_eq!(
            hex::encode(&raw),
            case["raw_hex"].as_str().unwrap(),
            "{name}"
        );

        // Re-encoding gives the same string.
        assert!(case["resave_equal"].as_bool().unwrap());
        assert_eq!(s.encode().as_str(), string, "{name}");

        // Encoding from the original input (including uncompressed IPv6 text) as well.
        let input = &case["input"];
        let from_input = StringSession {
            dc_id: u8::try_from(int(&input["dc_id"])).unwrap(),
            addr: input["server_address"].as_str().unwrap().parse().unwrap(),
            port: u16::try_from(int(&input["port"])).unwrap(),
            auth_key: s.auth_key.clone(),
        };
        assert_eq!(from_input.encode().as_str(), string, "{name}");
    }
}

#[test]
fn string_session_edge_cases() {
    let fixture = load_json("string_sessions.json");
    let edge = &fixture["edge_cases"];

    let zero = StringSession::decode(edge["all_zero_key"]["string"].as_str().unwrap()).unwrap();
    assert!(
        edge["all_zero_key"]["loaded_auth_key_is_none"]
            .as_bool()
            .unwrap()
    );
    assert!(zero.auth_key.is_none());
    assert_eq!(
        zero.encode().as_str(),
        edge["save_without_auth_key"].as_str().unwrap()
    );

    assert!(edge["empty_string_is_fresh_session"]["auth_key_hex"].is_null());
    assert_eq!(
        StringSession::decode("").unwrap_err(),
        StringSessionError::Empty
    );

    assert_eq!(
        edge["invalid_version_prefix"]["str"].as_str().unwrap(),
        "Not a valid string"
    );
    let valid = fixture["sessions"][0]["string"].as_str().unwrap();
    let wrong_prefix = format!("2{}", &valid[1..]);
    assert_eq!(
        StringSession::decode(&wrong_prefix).unwrap_err(),
        StringSessionError::BadVersion
    );
}

/// Copies the fixture into a scratch directory, reads it there, and checks the importer left
/// the file byte-for-byte unchanged and created no side files.
fn read_fixture_session(file: &str) -> (SqliteSessionFile, PathBuf, tempfile::TempDir) {
    let src = fixtures_dir().join(file.trim_start_matches("sessions/"));
    let original = std::fs::read(&src).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(src.file_name().unwrap());
    std::fs::write(&path, &original).unwrap();

    let session = SqliteSessionFile::read(&path).unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), original, "file was modified");
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "importer left files behind: {names:?}");
    (session, path, dir)
}

#[test]
fn sqlite_sessions_match_fixtures() {
    let fixture = load_json("sqlite_sessions.json");
    assert_eq!(fixture["schema_version"].as_i64(), Some(8));
    let sessions = fixture["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    for case in sessions {
        let name = case["name"].as_str().unwrap();
        let (s, path, _dir) = read_fixture_session(case["file"].as_str().unwrap());
        let tables = &case["tables"];
        assert_eq!(s.version, 8);

        // sessions
        let row = &tables["sessions"]["rows"][0];
        assert_eq!(i128::from(s.dc_id), int(&row[0]), "{name}");
        assert_eq!(s.server_address.as_deref(), row[1].as_str(), "{name}");
        assert_eq!(s.port.map(i128::from), opt_int(&row[2]), "{name}");
        assert_eq!(
            s.auth_key.as_ref().unwrap().as_bytes().to_vec(),
            bytes(&row[3])
        );
        assert_eq!(s.takeout_id.map(i128::from), opt_int(&row[4]), "{name}");
        let tmp = bytes(&row[5]);
        match &s.tmp_auth_key {
            Some(key) => assert_eq!(key.as_bytes().to_vec(), tmp, "{name}"),
            None => assert!(tmp.is_empty(), "{name}"),
        }
        let view = &case["session_view"];
        assert_eq!(
            i128::from(key_id(s.auth_key.as_ref().unwrap())),
            int(&view["auth_key_id"]),
            "{name}"
        );

        // entities
        let rows = tables["entities"]["rows"].as_array().unwrap();
        assert_eq!(s.entities.len(), rows.len(), "{name}");
        for (got, want) in s.entities.iter().zip(rows) {
            assert_eq!(i128::from(got.id), int(&want[0]));
            assert_eq!(i128::from(got.hash), int(&want[1]));
            assert_eq!(got.username.as_deref(), opt_str(&want[2]));
            assert_eq!(
                got.phone.clone(),
                opt_int(&want[3]).map(|p| p.to_string()),
                "phone of {}",
                got.id
            );
            assert_eq!(got.name.as_deref(), opt_str(&want[4]));
            assert_eq!(got.date.map(i128::from), opt_int(&want[5]));
        }

        // sent_files
        let rows = tables["sent_files"]["rows"].as_array().unwrap();
        assert_eq!(s.sent_files.len(), rows.len(), "{name}");
        for want in rows {
            let md5 = bytes(&want[0]);
            let got = s
                .sent_files
                .iter()
                .find(|f| f.md5 == md5 && i128::from(f.kind) == int(&want[2]))
                .unwrap();
            assert_eq!(i128::from(got.size), int(&want[1]));
            assert_eq!(i128::from(got.id), int(&want[3]));
            assert_eq!(i128::from(got.hash), int(&want[4]));
        }

        // update_state
        let rows = tables["update_state"]["rows"].as_array().unwrap();
        assert_eq!(s.update_states.len(), rows.len(), "{name}");
        for (got, want) in s.update_states.iter().zip(rows) {
            let fields = [got.id, got.pts, got.qts, got.date, got.seq];
            for (g, w) in fields.iter().zip(want.as_array().unwrap()) {
                assert_eq!(i128::from(*g), int(w), "{name}");
            }
        }

        check_store_view(&s, &path, view, tables);
    }
}

/// Imports into a memory store and replays the recorded lookups.
fn check_store_view(s: &SqliteSessionFile, path: &Path, view: &Value, tables: &Value) {
    let data: SessionData = s.to_session_data(path).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = rt.block_on(async {
        let store = Store::memory();
        store.import(data).await.unwrap();
        store
    });
    check_lookups(&store, view, tables);
}

fn check_lookups(store: &Store, view: &Value, tables: &Value) {
    // Account and channel update state.
    for pair in view["update_states"].as_array().unwrap() {
        let id = int(&pair[0]);
        let state = &pair[1];
        if id == 0 {
            let got = store.update_state().unwrap();
            assert_eq!(i128::from(got.pts), int(&state["pts"]));
            assert_eq!(i128::from(got.qts), int(&state["qts"]));
            assert_eq!(i128::from(got.seq), int(&state["seq"]));
            assert_eq!(i128::from(got.date), int(&state["date"]["$ts"]));
        } else {
            let pts = store.channel_pts(i64::try_from(id).unwrap()).unwrap();
            assert_eq!(i128::from(pts), int(&state["pts"]));
        }
    }
    assert_eq!(store.home_dc().map(i128::from), Some(int(&view["dc_id"])));
    assert_eq!(
        store.takeout_id().map(i128::from),
        opt_int(&view["takeout_id"])
    );

    // Every get_input_entity call, including the misses.
    for lookup in view["get_input_entity"].as_array().unwrap() {
        let key = &lookup["key"];
        let got = match key {
            Value::String(text) => store.resolve(PeerKey::Text(text)),
            other => store.resolve(PeerKey::Id(i64::try_from(int(other)).unwrap())),
        };
        let want = lookup
            .get("result")
            .map(|r| match r["_"].as_str().unwrap() {
                "InputPeerUser" => InputPeerRef::User {
                    user_id: i64::try_from(int(&r["user_id"])).unwrap(),
                    access_hash: i64::try_from(int(&r["access_hash"])).unwrap(),
                },
                "InputPeerChat" => InputPeerRef::Chat {
                    chat_id: i64::try_from(int(&r["chat_id"])).unwrap(),
                },
                "InputPeerChannel" => InputPeerRef::Channel {
                    channel_id: i64::try_from(int(&r["channel_id"])).unwrap(),
                    access_hash: i64::try_from(int(&r["access_hash"])).unwrap(),
                },
                other => panic!("unexpected result {other}"),
            });
        assert_eq!(got, want, "lookup {key}");
    }

    // Sent files: lookups recorded with an `error_class` are the ones whose row exists.
    for lookup in view["get_file"].as_array().unwrap() {
        let md5: [u8; 16] = hex::decode(lookup["md5"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let kind = match lookup["cls"].as_str().unwrap() {
            "InputPhoto" => SentFileKind::Photo,
            _ => SentFileKind::Document,
        };
        let key = SentFileKey {
            md5,
            size: i64::try_from(int(&lookup["size"])).unwrap(),
            kind,
        };
        let found = lookup.get("error_class").is_some();
        assert_eq!(store.sent_file(&key).is_some(), found, "get_file {lookup}");
    }

    // After the duplicate-username clean-up, each remaining username belongs to
    // the same peer in the store, and the peers that lost it have none.
    let after = view["entities_after_lookups"]["rows"].as_array().unwrap();
    let before = tables["entities"]["rows"].as_array().unwrap();
    for (row, original) in after.iter().zip(before) {
        let id = i64::try_from(int(&row[0])).unwrap();
        let entry = store.peer_by_marked_id(id).unwrap();
        match row[2].as_str() {
            Some(username) => {
                assert_eq!(entry.usernames, vec![username.to_owned()]);
                assert_eq!(store.peer_by_username(username).unwrap().marked_id(), id);
            }
            None => assert!(
                entry.usernames.is_empty(),
                "{id} kept {:?} (had {})",
                entry.usernames,
                original[2]
            ),
        }
    }
}
