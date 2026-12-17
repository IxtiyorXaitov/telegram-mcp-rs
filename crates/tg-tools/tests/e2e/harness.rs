//! One mocked account behind the real tool registry: calls go through the same pipeline as
//! `tools/call` (argument validation, the policy gate, the flood gate, error marking).

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tg_client::testkit::{self, MockTelegram, Reply, tl_json};
use tg_mcp::{Catalog, ServerOptions, TelegramMcpServer, ToolRegistry};
use tg_tools::App;
use tg_tools::runtime::{Account, Accounts};
use tl_api::enums;
use tl_api::runtime::Deserializable;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// Set by the sandbox test for the process it runs the tool tests in.
pub const SANDBOX: &str = "TG_TOOLS_E2E_SANDBOX";

/// The logged-in user.
pub const ME: i64 = 1000;
/// A contact with a username.
pub const ALICE: i64 = 101;
/// Another user.
pub const BOB: i64 = 102;
/// A basic group (marked id -201).
pub const GROUP: i64 = 201;
/// A supergroup (marked id -1000000000301).
pub const SUPERGROUP: i64 = 301;
/// A broadcast channel (marked id -1000000000302).
pub const CHANNEL: i64 = 302;

/// Bot API style id of a channel or supergroup.
#[must_use]
pub fn marked_channel(id: i64) -> i64 {
    -1_000_000_000_000 - id
}

pub fn user_json(id: i64) -> Value {
    match id {
        ME => json!({"_": "user", "self": true, "id": ME, "access_hash": 1,
            "first_name": "Me", "username": "me_user", "phone": "15550000000"}),
        ALICE => json!({"_": "user", "contact": true, "id": ALICE, "access_hash": ALICE * 10,
            "first_name": "Alice", "last_name": "Smith", "username": "alice"}),
        _ => json!({"_": "user", "id": id, "access_hash": id * 10, "first_name": "Bob"}),
    }
}

pub fn chat_json(id: i64) -> Value {
    match id {
        GROUP => json!({"_": "chat", "id": GROUP, "title": "Group",
            "participants_count": 3, "date": 1, "version": 1}),
        SUPERGROUP => json!({"_": "channel", "megagroup": true, "creator": true,
            "id": SUPERGROUP, "access_hash": SUPERGROUP * 10, "title": "Supergroup",
            "username": "supergroup", "date": 1}),
        _ => json!({"_": "channel", "broadcast": true, "creator": true, "id": id,
            "access_hash": id * 10, "title": "Channel", "username": "channel", "date": 1}),
    }
}

/// Decodes a JSON-described TL value.
pub fn tl<T: Deserializable>(v: &Value) -> T {
    let bytes = tl_json::encode(v).unwrap_or_else(|e| panic!("bad TL JSON: {e}"));
    T::from_bytes(&bytes).unwrap_or_else(|e| panic!("does not decode: {e:?}"))
}

/// A text message as Telegram sends it.
pub fn message_json(id: i32, peer: &Value, text: &str) -> Value {
    json!({"_": "message", "id": id, "peer_id": peer, "date": 1_700_000_000 + id,
        "message": text, "from_id": {"_": "peerUser", "user_id": ALICE}})
}

pub fn peer_user(id: i64) -> Value {
    json!({"_": "peerUser", "user_id": id})
}

pub fn peer_chat(id: i64) -> Value {
    json!({"_": "peerChat", "chat_id": id})
}

pub fn peer_channel(id: i64) -> Value {
    json!({"_": "peerChannel", "channel_id": id})
}

/// The users and chats every answer may carry.
pub fn world_users() -> Vec<Value> {
    [ME, ALICE, BOB].into_iter().map(user_json).collect()
}

pub fn world_chats() -> Vec<Value> {
    [GROUP, SUPERGROUP, CHANNEL]
        .into_iter()
        .map(chat_json)
        .collect()
}

/// `messages.messages` with the world's users and chats.
pub fn messages_json(messages: Vec<Value>) -> Value {
    json!({"_": "messages.messages", "messages": messages,
        "users": world_users(), "chats": world_chats(), "topics": []})
}

/// `updates` carrying `updates`, with the world's users and chats.
pub fn updates_json(updates: Vec<Value>) -> Value {
    json!({"_": "updates", "updates": updates, "users": world_users(),
        "chats": world_chats(), "date": 1_700_000_000, "seq": 0})
}

/// `messages.affectedMessages`.
pub fn affected() -> Value {
    json!({"_": "messages.affectedMessages", "pts": 10, "pts_count": 1})
}

/// `messages.affectedHistory` with nothing left.
pub fn affected_history() -> Value {
    json!({"_": "messages.affectedHistory", "pts": 10, "pts_count": 1, "offset": 0})
}

fn id_list(req: &Value, key: &str, field: &str) -> Vec<i64> {
    req[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| {
            if x["_"] == "inputUserSelf" {
                Some(ME)
            } else if x.is_i64() {
                x.as_i64()
            } else {
                x[field].as_i64()
            }
        })
        .collect()
}

/// Answers the lookups every tool makes (users, chats, usernames) from the fixed world.
fn script_world(tg: &MockTelegram) {
    tg.on_fn("users.getUsers", |req| {
        let users: Vec<Value> = id_list(&req.params, "id", "user_id")
            .into_iter()
            .map(user_json)
            .collect();
        Reply::tl(&Value::Array(users))
    });
    tg.on_fn("channels.getChannels", |req| {
        let chats: Vec<Value> = id_list(&req.params, "id", "channel_id")
            .into_iter()
            .map(chat_json)
            .collect();
        Reply::tl(&json!({"_": "messages.chats", "chats": chats}))
    });
    tg.on_fn("messages.getChats", |req| {
        let chats: Vec<Value> = id_list(&req.params, "id", "")
            .into_iter()
            .map(chat_json)
            .collect();
        Reply::tl(&json!({"_": "messages.chats", "chats": chats}))
    });
    tg.on_fn("contacts.resolveUsername", |req| {
        let name = req.params["username"].as_str().unwrap_or_default();
        let peer = match name {
            "alice" => peer_user(ALICE),
            "me_user" => peer_user(ME),
            "supergroup" => peer_channel(SUPERGROUP),
            "channel" => peer_channel(CHANNEL),
            _ => return Reply::error(400, "USERNAME_NOT_OCCUPIED"),
        };
        Reply::tl(&json!({"_": "contacts.resolvedPeer", "peer": peer,
            "users": world_users(), "chats": world_chats()}))
    });
    tg.on(
        "updates.getState",
        &json!({"_": "updates.state", "pts": 1, "qts": 0, "date": 1, "seq": 0, "unread_count": 0}),
    );
}

/// What a tool call returned.
#[derive(Debug)]
pub struct Outcome {
    pub text: String,
    pub is_error: bool,
}

impl Outcome {
    /// Panics unless the call succeeded; returns the text.
    #[track_caller]
    pub fn ok(&self) -> &str {
        assert!(!self.is_error, "tool failed: {}", self.text);
        &self.text
    }

    /// Panics unless the call was marked as an error; returns the text.
    #[track_caller]
    pub fn err(&self) -> &str {
        assert!(self.is_error, "tool did not fail: {}", self.text);
        &self.text
    }
}

pub struct Harness {
    pub tg: MockTelegram,
    pub server: TelegramMcpServer<App>,
    /// Updates fed back from answers to our own requests.
    pub own: std::sync::Mutex<mpsc::Receiver<enums::Updates>>,
}

impl Harness {
    /// One account, the whole world scripted, the process environment.
    pub async fn new() -> Self {
        Self::with_env(&[]).await
    }

    /// Like [`Harness::new`], with extra settings on top of the process environment.
    pub async fn with_env(vars: &[(&str, &str)]) -> Self {
        assert!(
            std::env::var_os(SANDBOX).is_some(),
            "tool tests run inside the `sandbox` test, which gives them a temporary home"
        );
        let tg = MockTelegram::new();
        script_world(&tg);
        let client = testkit::client(&tg).await;
        let users: Vec<enums::User> = world_users().iter().map(tl).collect();
        let chats: Vec<enums::Chat> = world_chats().iter().map(tl).collect();
        client.store().absorb_peers(&users, &chats);
        client
            .store()
            .session()
            .set_self_user(Some(tg_session::SelfUser { id: ME, bot: false }))
            .await
            .unwrap();
        let (own, own_rx) = testkit::own_updates();
        client.set_own_updates(own.clone());
        let (_batches_tx, batches) = mpsc::channel(1);
        let account = Account {
            label: "main".into(),
            client,
            updates: Mutex::new(batches),
            own,
            session_lock: std::sync::Mutex::new(None),
        };
        let accounts = Accounts::new(vec![Arc::new(account)]);
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let get = move |k: &str| vars.get(k).cloned().or_else(|| std::env::var(k).ok());
        let app = App::from_env(accounts, get);
        let mut registry = ToolRegistry::<App>::new();
        tg_tools::tools::register(&mut registry).unwrap();
        let server = TelegramMcpServer::new(
            Catalog::embedded().unwrap(),
            tg_tools::app::with_call_scope(&registry),
            Arc::new(app),
            ServerOptions::default(),
        )
        .unwrap();
        tg.clear_requests();
        Self {
            tg,
            server,
            own: std::sync::Mutex::new(own_rx),
        }
    }

    /// Calls a tool by name with JSON arguments.
    pub async fn call(&self, tool: &str, args: Value) -> Outcome {
        let Value::Object(args) = args else {
            panic!("arguments must be an object");
        };
        let result = self
            .server
            .call_tool_result(tool, Some(args), CancellationToken::new(), None)
            .await;
        let v = serde_json::to_value(&result).unwrap();
        let text = v["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Outcome {
            text,
            is_error: v["isError"].as_bool().unwrap_or(false),
        }
    }

    /// Names of the requests sent since the harness was built.
    pub fn names(&self) -> Vec<String> {
        self.tg.names()
    }

    /// The one request named `method`.
    #[track_caller]
    pub fn sent_once(&self, method: &str) -> Value {
        self.tg.sent_once(method)
    }

    /// Requests named `method`.
    pub fn sent(&self, method: &str) -> Vec<Value> {
        self.tg.sent(method)
    }

    /// Asserts that nothing but lookups reached Telegram.
    #[track_caller]
    pub fn assert_no_writes(&self) {
        let lookups = [
            "users.getUsers",
            "channels.getChannels",
            "messages.getChats",
            "contacts.resolveUsername",
        ];
        let writes: Vec<String> = self
            .names()
            .into_iter()
            .filter(|n| !lookups.contains(&n.as_str()))
            .collect();
        assert!(writes.is_empty(), "unexpected requests: {writes:?}");
    }

    /// Asserts that no request at all was sent.
    #[track_caller]
    pub fn assert_nothing_sent(&self) {
        assert!(
            self.names().is_empty(),
            "requests were sent: {:?}",
            self.names()
        );
    }
}

/// The folder file tools may use (`TELEGRAM_ALLOWED_ROOTS` of the sandbox).
pub fn files_root() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("TELEGRAM_ALLOWED_ROOTS").unwrap())
}

/// Input peer JSON the client sends for a world peer.
pub fn input_peer(id: i64) -> Value {
    match id {
        ME => json!({"_": "inputPeerSelf"}),
        GROUP => json!({"_": "inputPeerChat", "chat_id": GROUP}),
        SUPERGROUP | CHANNEL => {
            json!({"_": "inputPeerChannel", "channel_id": id, "access_hash": id * 10})
        }
        _ => json!({"_": "inputPeerUser", "user_id": id, "access_hash": id * 10}),
    }
}

pub fn input_channel(id: i64) -> Value {
    json!({"_": "inputChannel", "channel_id": id, "access_hash": id * 10})
}

pub fn input_user(id: i64) -> Value {
    if id == ME {
        return json!({"_": "inputUserSelf"});
    }
    json!({"_": "inputUser", "user_id": id, "access_hash": id * 10})
}

/// Builds a JSON object from pairs (for arguments with computed keys).
pub fn obj(pairs: &[(&str, Value)]) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert((*k).to_owned(), v.clone());
    }
    Value::Object(m)
}
