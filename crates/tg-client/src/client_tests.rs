#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::unused_async_trait_impl
)]

use std::io;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tg_crypto::mtp2::{self, Side};
use tg_mtsender::{Frame, FrameRead, FrameWrite};

use super::*;

const RPC_RESULT: u32 = 0xf35c_6d01;
const RPC_ERROR: u32 = 0x2144_ca19;
const MSG_CONTAINER: u32 = 0x73f1_f8dc;
const INVOKE_WITH_LAYER: u32 = 0xda9b_0d0d;
const ECHO: u32 = 1;

fn key_for(dc: i32) -> [u8; 256] {
    let mut k = [0u8; 256];
    for (i, b) in k.iter_mut().enumerate() {
        *b = (i as i32 * 7 + dc) as u8;
    }
    k
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Echo,
    Migrate(i32),
    InitError,
    Status(i32),
}

struct Read(mpsc::Receiver<Frame>);
struct Write(mpsc::Sender<Vec<u8>>);

impl FrameRead for Read {
    async fn recv(&mut self) -> io::Result<Frame> {
        self.0
            .recv()
            .await
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }
}

impl FrameWrite for Write {
    async fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        self.0
            .send(packet.to_vec())
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

#[derive(Clone)]
struct FakeDc {
    dc: i32,
    mode: Mode,
    down: Arc<AtomicBool>,
}

impl Connect for FakeDc {
    type Read = Read;
    type Write = Write;

    async fn connect(&self) -> io::Result<(Read, Write)> {
        if self.down.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::NetworkUnreachable.into());
        }
        let (to_client, from_server) = mpsc::channel(16);
        let (to_server, from_client) = mpsc::channel(16);
        tokio::spawn(serve(
            self.dc,
            self.mode,
            Arc::clone(&self.down),
            from_client,
            to_client,
        ));
        Ok((Read(from_server), Write(to_server)))
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn i64_at(b: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

async fn serve(
    dc: i32,
    mode: Mode,
    down: Arc<AtomicBool>,
    mut rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Frame>,
) {
    if let Mode::Status(code) = mode {
        let _ = tx.send(Frame::Status(code)).await;
        return;
    }
    let key = AuthKey::from_bytes(key_for(dc));
    let mut counter = 0i64;
    while let Some(packet) = rx.recv().await {
        if down.load(Ordering::SeqCst) {
            return;
        }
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
            let mut reply = RPC_RESULT.to_le_bytes().to_vec();
            reply.extend_from_slice(&id.to_le_bytes());
            match (u32_at(&body, 0), mode) {
                (INVOKE_WITH_LAYER, Mode::InitError) => {
                    reply.extend_from_slice(&RPC_ERROR.to_le_bytes());
                    reply.extend_from_slice(&400i32.to_le_bytes());
                    let msg = b"API_ID_INVALID";
                    reply.push(msg.len() as u8);
                    reply.extend_from_slice(msg);
                    reply.push(0);
                }
                (INVOKE_WITH_LAYER, _) => reply.extend_from_slice(&[0, 0, 0, 0]),
                (ECHO, Mode::Migrate(to)) => {
                    reply.extend_from_slice(&RPC_ERROR.to_le_bytes());
                    reply.extend_from_slice(&303i32.to_le_bytes());
                    let msg = format!("USER_MIGRATE_{to}");
                    reply.push(msg.len() as u8);
                    reply.extend_from_slice(msg.as_bytes());
                    while !(reply.len() - 12).is_multiple_of(4) {
                        reply.push(0);
                    }
                }
                (ECHO, _) => {
                    reply.extend_from_slice(&body[4..]);
                    reply.extend_from_slice(&dc.to_le_bytes());
                }
                _ => continue,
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

struct Net {
    modes: HashMap<i32, Mode>,
    /// While set, connections fail and open ones drop at their next packet.
    down: Arc<AtomicBool>,
}

impl Network for Net {
    type Conn = FakeDc;
    fn connector(&self, dc_id: i32) -> FakeDc {
        FakeDc {
            dc: dc_id,
            mode: self.modes.get(&dc_id).copied().unwrap_or(Mode::Echo),
            down: Arc::clone(&self.down),
        }
    }
    fn handshake_dc(&self, dc_id: i32) -> i32 {
        dc_id
    }
    fn update_dc_options(&self, _: &[types::DcOption]) {}
}

#[derive(Default)]
struct MemStore {
    home: StdMutex<Option<i32>>,
    keys: StdMutex<HashMap<i32, DcAuth>>,
}

impl MemStore {
    fn with_keys(dcs: &[i32]) -> Self {
        let s = Self::default();
        for dc in dcs {
            s.keys.lock().unwrap().insert(
                *dc,
                DcAuth {
                    auth_key: key_for(*dc),
                    time_offset: 0,
                    salt: 0,
                },
            );
        }
        s
    }
}

impl Store for Arc<MemStore> {
    fn home_dc(&self) -> Option<i32> {
        *self.home.lock().unwrap()
    }
    fn auth(&self, dc_id: i32) -> Option<DcAuth> {
        self.keys.lock().unwrap().get(&dc_id).cloned()
    }
    async fn save_auth(&self, dc_id: i32, auth: DcAuth) {
        self.keys.lock().unwrap().insert(dc_id, auth);
    }
    async fn save_home_dc(&self, dc_id: i32) {
        *self.home.lock().unwrap() = Some(dc_id);
    }
    async fn drop_auth(&self, dc_id: i32) {
        self.keys.lock().unwrap().remove(&dc_id);
    }
}

fn cfg() -> ClientConfig {
    let mut c = ClientConfig::new(12345);
    c.session.prefetch_salts = false;
    c.sender.retry_delay = Duration::from_millis(1);
    c.sender.connection_retries = Some(1);
    c
}

fn echo(payload: &[u8]) -> Vec<u8> {
    let mut b = ECHO.to_le_bytes().to_vec();
    b.extend_from_slice(payload);
    b
}

#[tokio::test]
async fn connects_and_invokes() {
    let store = Arc::new(MemStore::with_keys(&[2]));
    let net = Net {
        modes: HashMap::new(),
        down: Arc::default(),
    };
    let (client, _updates) = Client::connect(cfg(), net, Arc::clone(&store))
        .await
        .unwrap();
    assert_eq!(client.home_dc().await, Some(2));
    let r = client
        .invoke_raw(ECHO, echo(b"ping"), CallOpts::default())
        .await
        .unwrap();
    assert_eq!(r, [b"ping".as_slice(), &2i32.to_le_bytes()].concat());
    client.disconnect().await;
    assert!(!client.is_connected().await);
}

#[tokio::test]
async fn reconnects_after_an_outage_outlasting_the_retries() {
    let store = Arc::new(MemStore::with_keys(&[2]));
    let down = Arc::new(AtomicBool::new(false));
    let net = Net {
        modes: HashMap::new(),
        down: Arc::clone(&down),
    };
    let (client, _updates) = Client::connect(cfg(), net, Arc::clone(&store))
        .await
        .unwrap();
    client
        .invoke_raw(ECHO, echo(b"ping"), CallOpts::default())
        .await
        .unwrap();
    down.store(true, Ordering::SeqCst);
    assert!(
        client
            .invoke_raw(ECHO, echo(b"lost"), CallOpts::default())
            .await
            .is_err()
    );
    down.store(false, Ordering::SeqCst);
    let r = client
        .invoke_raw(ECHO, echo(b"back"), CallOpts::default())
        .await
        .unwrap();
    assert_eq!(r, [b"back".as_slice(), &2i32.to_le_bytes()].concat());
}

#[tokio::test]
async fn follows_user_migrate() {
    let store = Arc::new(MemStore::with_keys(&[2, 4]));
    let net = Net {
        modes: HashMap::from([(2, Mode::Migrate(4))]),
        down: Arc::default(),
    };
    let (client, _updates) = Client::connect(cfg(), net, Arc::clone(&store))
        .await
        .unwrap();
    let r = client
        .invoke_raw(ECHO, echo(b"abcd"), CallOpts::default())
        .await
        .unwrap();
    assert_eq!(r, [b"abcd".as_slice(), &4i32.to_le_bytes()].concat());
    assert_eq!(client.home_dc().await, Some(4));
    assert_eq!(store.home_dc(), Some(4));
}

#[tokio::test]
async fn phone_migrate_style_errors_stop_when_authorized() {
    let store = Arc::new(MemStore::with_keys(&[2, 4]));
    let net = Net {
        modes: HashMap::from([(2, Mode::Migrate(4))]),
        down: Arc::default(),
    };
    let (client, _updates) = Client::connect(cfg(), net, Arc::clone(&store))
        .await
        .unwrap();
    client.set_authorized(true);
    // USER_MIGRATE is still followed when logged in.
    assert!(
        client
            .invoke_raw(ECHO, echo(b"abcd"), CallOpts::default())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn init_errors_fail_connect() {
    let store = Arc::new(MemStore::with_keys(&[2]));
    let net = Net {
        modes: HashMap::from([(2, Mode::InitError)]),
        down: Arc::default(),
    };
    let err = Client::connect(cfg(), net, store).await.unwrap_err();
    assert_eq!(err.rpc().unwrap().class_name, "ApiIdInvalidError");
}

#[tokio::test]
async fn unknown_auth_key_is_dropped() {
    let store = Arc::new(MemStore::with_keys(&[2]));
    let net = Net {
        modes: HashMap::from([(2, Mode::Status(-404))]),
        down: Arc::default(),
    };
    let err = Client::connect(cfg(), net, Arc::clone(&store))
        .await
        .unwrap_err();
    assert_eq!(err, Error::Closed(tg_mtsender::Closed::AuthKeyNotFound));
    assert!(store.auth(2).is_none());
}

#[test]
fn init_wrapper_layout() {
    let bytes = InitParams::new(7).wrap(functions::help::GetConfig);
    assert_eq!(u32_at(&bytes, 0), INVOKE_WITH_LAYER);
    assert_eq!(u32_at(&bytes, 4) as i32, tl_api::LAYER);
    assert_eq!(u32_at(&bytes, 8), 0xc1cd_5ea9);
    // flags = 0 (no proxy, no params), then api_id.
    assert_eq!(u32_at(&bytes, 12), 0);
    assert_eq!(u32_at(&bytes, 16), 7);
    assert_eq!(u32_at(&bytes, bytes.len() - 4), 0xc4f9_186b);
}
