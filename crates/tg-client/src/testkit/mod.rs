//! A scripted Telegram server for tests.
//!
//! [`MockTelegram`] answers every request by its schema name with a scripted reply and records
//! what was sent; [`client`] builds a logged-in [`Client`] over it, of the same type the
//! application uses (`Client<TcpNetwork, SessionStore>`). Requests and answers are JSON (see
//! [`tl_json`]):
//!
//! ```ignore
//! let tg = MockTelegram::new();
//! tg.on("messages.deleteMessages", &json!({"_": "messages.affectedMessages", "pts": 1, "pts_count": 1}));
//! let client = testkit::client(&tg).await;
//! // ... run the code under test ...
//! assert_eq!(tg.sent("messages.deleteMessages")[0]["id"], json!([5]));
//! ```
//!
//! Only built for tests (the `testkit` feature).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::unused_async_trait_impl,
    clippy::missing_panics_doc
)]

pub mod tl_json;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tg_crypto::AuthKey;
use tg_crypto::mtp2::{self, Side};
use tg_mtsender::{Frame, FrameRead, FrameWrite, Incoming};
use tg_net::DcEnvironment;
use tl_api::types;
use tokio::sync::mpsc;

use crate::client::{Client, ClientConfig, DcAuth};
use crate::net::TcpNetwork;
use crate::store::SessionStore;

const RPC_RESULT: u32 = 0xf35c_6d01;
const RPC_ERROR: u32 = 0x2144_ca19;
const MSG_CONTAINER: u32 = 0x73f1_f8dc;
const GZIP_PACKED: u32 = 0x3072_cfa1;
const INVOKE_WITH_LAYER: u32 = 0xda9b_0d0d;
const INVOKE_AFTER_MSG: u32 = 0xcb9f_372d;
const INVOKE_WITHOUT_UPDATES: u32 = 0xbf94_59b7;
const MSGS_ACK: u32 = 0x62d6_b459;
const PING: u32 = 0x7abe_77ec;
const PING_DELAY_DISCONNECT: u32 = 0xf342_7b8c;

/// What the server answers.
#[derive(Debug, Clone)]
pub enum Reply {
    /// Serialized result.
    Ok(Vec<u8>),
    /// `rpc_error`.
    Err(i32, String),
}

impl Reply {
    /// An answer written as JSON (see [`tl_json::encode`]).
    ///
    /// # Panics
    /// When the JSON does not describe a TL value.
    #[must_use]
    pub fn tl(value: &Value) -> Self {
        Self::Ok(tl_json::encode(value).unwrap_or_else(|e| panic!("bad scripted answer: {e}")))
    }

    /// An RPC error.
    #[must_use]
    pub fn error(code: i32, message: &str) -> Self {
        Self::Err(code, message.to_owned())
    }
}

type Responder = Arc<dyn Fn(&[u8]) -> Reply + Send + Sync>;

/// One request the server received.
#[derive(Debug, Clone)]
pub struct Request {
    /// Schema name (`messages.sendMessage`), or `#xxxxxxxx` for an unknown id.
    pub name: String,
    /// The request as JSON (`Value::Null` when it could not be decoded).
    pub params: Value,
    /// The raw body.
    pub body: Vec<u8>,
}

type Handler = Arc<dyn Fn(&Request) -> Reply + Send + Sync>;

#[derive(Default)]
struct Script {
    /// Answers used once, in order, before the lasting one.
    once: HashMap<String, Vec<Handler>>,
    always: HashMap<String, Handler>,
    seen: Vec<Request>,
}

/// The scripted server. Cheap to clone; clones share the script and the request log.
#[derive(Clone, Default)]
pub struct MockTelegram {
    script: Arc<Mutex<Script>>,
}

impl std::fmt::Debug for MockTelegram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockTelegram").finish_non_exhaustive()
    }
}

fn check_name(method: &str) {
    assert!(
        tl_json::id_of(method).is_some(),
        "{method} is not in the schema"
    );
}

impl MockTelegram {
    /// A server with nothing scripted: every request fails with `400 MOCK_NOT_SCRIPTED`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Script> {
        self.script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Answers every `method` request with `answer` (JSON, see [`tl_json::encode`]).
    pub fn on(&self, method: &str, answer: &Value) {
        let reply = Reply::tl(answer);
        self.on_fn(method, move |_| reply.clone());
    }

    /// Answers the next `method` request with `answer`; queued answers go first, in order.
    pub fn once(&self, method: &str, answer: &Value) {
        let reply = Reply::tl(answer);
        self.once_fn(method, move |_| reply.clone());
    }

    /// Answers every `method` request with what `f` returns.
    pub fn on_fn(&self, method: &str, f: impl Fn(&Request) -> Reply + Send + Sync + 'static) {
        check_name(method);
        self.lock().always.insert(method.to_owned(), Arc::new(f));
    }

    /// Answers the next `method` request with what `f` returns.
    pub fn once_fn(&self, method: &str, f: impl Fn(&Request) -> Reply + Send + Sync + 'static) {
        check_name(method);
        self.lock()
            .once
            .entry(method.to_owned())
            .or_default()
            .push(Arc::new(f));
    }

    /// Fails every `method` request with an RPC error.
    pub fn fail(&self, method: &str, code: i32, message: &str) {
        let message = message.to_owned();
        self.on_fn(method, move |_| Reply::Err(code, message.clone()));
    }

    /// Every request received so far, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<Request> {
        self.lock().seen.clone()
    }

    /// Names of the requests received so far, in order.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.lock().seen.iter().map(|r| r.name.clone()).collect()
    }

    /// The `method` requests received so far, as JSON.
    #[must_use]
    pub fn sent(&self, method: &str) -> Vec<Value> {
        self.lock()
            .seen
            .iter()
            .filter(|r| r.name == method)
            .map(|r| r.params.clone())
            .collect()
    }

    /// The only `method` request received.
    ///
    /// # Panics
    /// When there is not exactly one.
    #[must_use]
    pub fn sent_once(&self, method: &str) -> Value {
        let mut all = self.sent(method);
        assert_eq!(
            all.len(),
            1,
            "expected one {method}, requests were {:?}",
            self.names()
        );
        all.remove(0)
    }

    /// Forgets the requests received so far (the script stays).
    pub fn clear_requests(&self) {
        self.lock().seen.clear();
    }

    fn respond(&self, body: &[u8]) -> Reply {
        let id = u32_at(body, 0);
        let name = tl_json::name_of(id).unwrap_or_else(|| format!("#{id:08x}"));
        let params = tl_json::decode(body).unwrap_or(Value::Null);
        let req = Request {
            name: name.clone(),
            params,
            body: body.to_vec(),
        };
        let handler = {
            let mut script = self.lock();
            script.seen.push(req.clone());
            let queued = script
                .once
                .get_mut(&name)
                .filter(|q| !q.is_empty())
                .map(|q| q.remove(0));
            queued.or_else(|| script.always.get(&name).cloned())
        };
        match handler {
            Some(h) => h(&req),
            None => Reply::error(400, "MOCK_NOT_SCRIPTED"),
        }
    }

    /// A new in-memory connection to this server.
    pub(crate) fn open(&self) -> (MockRead, MockWrite) {
        let this = self.clone();
        open(Arc::new(move |body: &[u8]| this.respond(body)))
    }
}

/// The test auth key shared by the server and every client.
fn key() -> [u8; 256] {
    let mut k = [0u8; 256];
    for (i, b) in k.iter_mut().enumerate() {
        *b = (i * 13 + 5) as u8;
    }
    k
}

/// Receiving half of an in-memory connection.
#[derive(Debug)]
pub struct MockRead(mpsc::Receiver<Frame>);

/// Sending half of an in-memory connection.
#[derive(Debug)]
pub struct MockWrite(mpsc::Sender<Vec<u8>>);

impl FrameRead for MockRead {
    async fn recv(&mut self) -> io::Result<Frame> {
        self.0
            .recv()
            .await
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }
}

impl FrameWrite for MockWrite {
    async fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        self.0
            .send(packet.to_vec())
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

fn open(respond: Responder) -> (MockRead, MockWrite) {
    let (to_client, from_server) = mpsc::channel(64);
    let (to_server, from_client) = mpsc::channel(64);
    tokio::spawn(serve(respond, from_client, to_client));
    (MockRead(from_server), MockWrite(to_server))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn i64_at(b: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn tl_string(out: &mut Vec<u8>, s: &[u8]) {
    let start = out.len();
    if s.len() < 254 {
        out.push(s.len() as u8);
    } else {
        out.push(254);
        out.extend_from_slice(&(s.len() as u32).to_le_bytes()[..3]);
    }
    out.extend_from_slice(s);
    while !(out.len() - start).is_multiple_of(4) {
        out.push(0);
    }
}

fn tl_bytes(b: &[u8]) -> Vec<u8> {
    let (len, head) = if b[0] == 254 {
        (
            usize::from(b[1]) | usize::from(b[2]) << 8 | usize::from(b[3]) << 16,
            4,
        )
    } else {
        (usize::from(b[0]), 1)
    };
    b[head..head + len].to_vec()
}

/// The request inside `gzip_packed`, `invokeAfterMsg` and `invokeWithoutUpdates`.
fn unwrap_request(body: Vec<u8>) -> Vec<u8> {
    match u32_at(&body, 0) {
        GZIP_PACKED => {
            use std::io::Read as _;
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(&tl_bytes(&body[4..])[..])
                .read_to_end(&mut out)
                .unwrap();
            unwrap_request(out)
        }
        INVOKE_AFTER_MSG => unwrap_request(body[12..].to_vec()),
        INVOKE_WITHOUT_UPDATES => unwrap_request(body[4..].to_vec()),
        _ => body,
    }
}

async fn serve(respond: Responder, mut rx: mpsc::Receiver<Vec<u8>>, tx: mpsc::Sender<Frame>) {
    let key = AuthKey::from_bytes(key());
    let mut counter = 0i64;
    while let Some(packet) = rx.recv().await {
        let plain = mtp2::decrypt_data_v2(&packet, &key, Side::Client).unwrap();
        let session_id = i64_at(&plain, 8);
        let len = u32_at(&plain, 28) as usize;
        let body = plain[32..32 + len].to_vec();
        let mut messages = Vec::new();
        if u32_at(&body, 0) == MSG_CONTAINER {
            let mut at = 8;
            for _ in 0..u32_at(&body, 4) {
                let l = u32_at(&body, at + 12) as usize;
                messages.push((i64_at(&body, at), body[at + 16..at + 16 + l].to_vec()));
                at += 16 + l;
            }
        } else {
            messages.push((i64_at(&plain, 16), body));
        }
        for (id, body) in messages {
            let body = unwrap_request(body);
            let ctor = u32_at(&body, 0);
            // Only requests get answers (acks, pings and the like are ignored).
            let answer = if ctor == INVOKE_WITH_LAYER {
                Reply::Ok(vec![0, 0, 0, 0])
            } else if ctor == MSGS_ACK || ctor == PING || ctor == PING_DELAY_DISCONNECT {
                continue;
            } else {
                respond(&body)
            };
            let mut reply = RPC_RESULT.to_le_bytes().to_vec();
            reply.extend_from_slice(&id.to_le_bytes());
            match answer {
                Reply::Ok(b) => reply.extend_from_slice(&b),
                Reply::Err(code, msg) => {
                    reply.extend_from_slice(&RPC_ERROR.to_le_bytes());
                    reply.extend_from_slice(&code.to_le_bytes());
                    tl_string(&mut reply, msg.as_bytes());
                }
            }
            counter += 4;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let mut p = Vec::new();
            p.extend_from_slice(&0i64.to_le_bytes());
            p.extend_from_slice(&session_id.to_le_bytes());
            p.extend_from_slice(&((now << 32) | counter | 1).to_le_bytes());
            p.extend_from_slice(&1i32.to_le_bytes());
            p.extend_from_slice(&(reply.len() as i32).to_le_bytes());
            p.extend_from_slice(&reply);
            let pad = vec![0u8; mtp2::padding_len(p.len())];
            let enc = mtp2::encrypt_data_v2(&p, &pad, &key, Side::Server).unwrap();
            if tx.send(Frame::Packet(enc)).await.is_err() {
                return;
            }
        }
    }
}

/// A session store in memory that already holds the test auth key for DCs 1 to 5, home DC 2.
pub async fn store() -> SessionStore {
    let store = SessionStore::new(Arc::new(tg_session::Store::memory()), DcEnvironment::Test);
    for dc in 1..=5 {
        crate::client::Store::save_auth(
            &store,
            dc,
            DcAuth {
                auth_key: key(),
                time_offset: 0,
                salt: 0,
            },
        )
        .await;
    }
    crate::client::Store::save_home_dc(&store, 2).await;
    store
}

/// Settings for clients of the mock: no salt prefetch, quick retries.
#[must_use]
pub fn config() -> ClientConfig {
    let mut cfg = ClientConfig::new(1);
    cfg.session.prefetch_salts = false;
    cfg.sender.retry_delay = Duration::from_millis(1);
    cfg.sender.connection_retries = Some(1);
    cfg
}

/// A client connected to `mock` over [`store`], not yet marked as logged in, with its stream
/// of incoming events.
pub async fn connect(
    mock: &MockTelegram,
    store: SessionStore,
) -> (Client<TcpNetwork, SessionStore>, mpsc::Receiver<Incoming>) {
    Client::connect(config(), TcpNetwork::mock(mock.clone()), store)
        .await
        .unwrap()
}

/// A logged-in client connected to `mock`.
pub async fn client(mock: &MockTelegram) -> Client<TcpNetwork, SessionStore> {
    let (client, _incoming) = connect(mock, store().await).await;
    client.set_authorized(true);
    client
}

/// Input for own updates that goes nowhere but a receiver the caller may read or drop.
#[must_use]
pub fn own_updates() -> (
    crate::updates::OwnUpdates,
    mpsc::Receiver<tl_api::enums::Updates>,
) {
    let (tx, rx) = mpsc::channel(256);
    (crate::updates::OwnUpdates::for_tests(tx), rx)
}

/// Older helpers of the crate's own tests: a client whose network is a closure over raw bodies.
#[cfg(test)]
mod raw {
    use super::{Arc, Client, Mutex, Reply, Responder, SessionStore, types};
    use crate::client::Network;

    #[derive(Clone)]
    pub(crate) struct Dc(Responder);

    impl tg_mtsender::Connect for Dc {
        type Read = super::MockRead;
        type Write = super::MockWrite;

        async fn connect(&self) -> std::io::Result<(super::MockRead, super::MockWrite)> {
            Ok(super::open(Arc::clone(&self.0)))
        }
    }

    pub(crate) struct Net(Responder);

    impl Network for Net {
        type Conn = Dc;
        fn connector(&self, _: i32) -> Dc {
            Dc(Arc::clone(&self.0))
        }
        fn handshake_dc(&self, dc_id: i32) -> i32 {
            dc_id
        }
        fn update_dc_options(&self, _: &[types::DcOption]) {}
    }

    /// Requests seen by the server, decoded by the test.
    pub(crate) type Log = Arc<Mutex<Vec<Vec<u8>>>>;

    /// A logged-in client on DC 2 whose requests go to `respond`.
    pub(crate) async fn client(
        respond: impl Fn(&[u8]) -> Reply + Send + Sync + 'static,
    ) -> (Client<Net, SessionStore>, Log) {
        let log: Log = Arc::default();
        let seen = Arc::clone(&log);
        let responder: Responder = Arc::new(move |body: &[u8]| {
            seen.lock().unwrap().push(body.to_vec());
            respond(body)
        });
        let store = super::store().await;
        let (client, _updates) = Client::connect(super::config(), Net(responder), store)
            .await
            .unwrap();
        client.set_authorized(true);
        (client, log)
    }
}

#[cfg(test)]
pub(crate) use raw::{Log, Net, client as raw_client};

/// A plain text message with the given id (also used as its date).
#[must_use]
pub fn message(id: i32, peer: tl_api::enums::Peer) -> tl_api::enums::Message {
    let from = None;
    tl_api::enums::Message::Message(Box::new(types::Message {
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn scripted_answers_and_request_log() {
        let tg = MockTelegram::new();
        tg.on(
            "users.getUsers",
            &json!([{"_": "user", "self": true, "id": 42, "access_hash": 1, "first_name": "Me"}]),
        );
        tg.once(
            "help.getNearestDc",
            &json!({"_": "nearestDc", "country": "NL", "this_dc": 2, "nearest_dc": 2}),
        );
        let client = client(&tg).await;
        let me = client.get_me().await.unwrap().unwrap();
        assert_eq!((me.id, me.first_name.as_deref()), (42, Some("Me")));
        let near = client
            .invoke(&tl_api::functions::help::GetNearestDc)
            .await
            .unwrap();
        let tl_api::enums::NearestDc::NearestDc(near) = near else {
            panic!("not nearestDc");
        };
        assert_eq!(near.country, "NL");
        // Used up: the next one is not scripted.
        let err = client
            .invoke(&tl_api::functions::help::GetNearestDc)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("MOCK_NOT_SCRIPTED"), "{err}");
        assert_eq!(
            tg.sent_once("users.getUsers"),
            json!({"_": "users.getUsers", "id": [{"_": "inputUserSelf"}]})
        );
        assert_eq!(
            tg.names(),
            ["users.getUsers", "help.getNearestDc", "help.getNearestDc"]
        );
        tg.fail("help.getNearestDc", 420, "FLOOD_WAIT_0");
        tg.clear_requests();
        assert!(tg.requests().is_empty());
    }
}
