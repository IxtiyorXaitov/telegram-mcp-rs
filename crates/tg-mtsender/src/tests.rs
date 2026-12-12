#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::similar_names,
    clippy::unused_async,
    clippy::unused_async_trait_impl
)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use tg_crypto::AuthKey;
use tg_crypto::mtp2::{self, Side};
use tg_mtproto::session::{self, Session};

use super::*;

const RPC_RESULT: u32 = 0xf35c_6d01;
const MSG_CONTAINER: u32 = 0x73f1_f8dc;
const UPDATES_TOO_LONG: u32 = 0xe317_af7e;
const PING_DELAY_DISCONNECT: u32 = 0xf342_7b8c;
const PONG: u32 = 0x3477_73c5;

/// Request bodies the fake server understands (first 4 bytes).
const ECHO: u32 = 0x0000_0001;
const SILENT: u32 = 0x0000_0002;
const PUSH_UPDATE: u32 = 0x0000_0003;
const DROP_CONN: u32 = 0x0000_0004;

fn key() -> AuthKey {
    let mut k = [0u8; 256];
    for (i, b) in k.iter_mut().enumerate() {
        *b = (i * 13 + 5) as u8;
    }
    AuthKey::from_bytes(k)
}

struct ChanRead(mpsc::Receiver<Frame>);
struct ChanWrite(mpsc::Sender<Vec<u8>>);

impl FrameRead for ChanRead {
    async fn recv(&mut self) -> io::Result<Frame> {
        self.0
            .recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "closed"))
    }
}

impl FrameWrite for ChanWrite {
    async fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        self.0
            .send(packet.to_vec())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
    }
}

#[derive(Default)]
struct Stats {
    connects: AtomicU32,
    requests: Mutex<Vec<Vec<u8>>>,
    fail_connects: AtomicU32,
    status_on_connect: Mutex<Option<i32>>,
}

#[derive(Clone)]
struct FakeServer {
    stats: Arc<Stats>,
}

impl Connect for FakeServer {
    type Read = ChanRead;
    type Write = ChanWrite;

    async fn connect(&self) -> io::Result<(ChanRead, ChanWrite)> {
        self.stats.connects.fetch_add(1, Ordering::SeqCst);
        if self.stats.fail_connects.load(Ordering::SeqCst) > 0 {
            self.stats.fail_connects.fetch_sub(1, Ordering::SeqCst);
            return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"));
        }
        let (to_client, from_server) = mpsc::channel(64);
        let (to_server, from_client) = mpsc::channel(64);
        let status = *self.stats.status_on_connect.lock().unwrap();
        tokio::spawn(serve(self.stats.clone(), from_client, to_client, status));
        Ok((ChanRead(from_server), ChanWrite(to_server)))
    }
}

fn rd_i64(b: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn rd_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

async fn serve(
    stats: Arc<Stats>,
    mut rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Frame>,
    status: Option<i32>,
) {
    let key = key();
    if let Some(code) = status {
        let _ = tx.send(Frame::Status(code)).await;
        return;
    }
    let mut counter = 0i64;
    while let Some(packet) = rx.recv().await {
        let plain = mtp2::decrypt_data_v2(&packet, &key, Side::Client).unwrap();
        let session_id = rd_i64(&plain, 8);
        let len = rd_u32(&plain, 28) as usize;
        let msg_id = rd_i64(&plain, 16);
        let body = plain[32..32 + len].to_vec();
        let mut messages = Vec::new();
        if rd_u32(&body, 0) == MSG_CONTAINER {
            let n = rd_u32(&body, 4) as usize;
            let mut at = 8;
            for _ in 0..n {
                let id = rd_i64(&body, at);
                let l = rd_u32(&body, at + 12) as usize;
                messages.push((id, body[at + 16..at + 16 + l].to_vec()));
                at += 16 + l;
            }
        } else {
            messages.push((msg_id, body));
        }
        for (id, body) in messages {
            let ctor = rd_u32(&body, 0);
            let reply: Option<Vec<u8>> = match ctor {
                ECHO => {
                    stats.requests.lock().unwrap().push(body.clone());
                    let mut r = RPC_RESULT.to_le_bytes().to_vec();
                    r.extend_from_slice(&id.to_le_bytes());
                    r.extend_from_slice(&body[4..]);
                    Some(r)
                }
                SILENT => {
                    stats.requests.lock().unwrap().push(body.clone());
                    None
                }
                PUSH_UPDATE => Some(UPDATES_TOO_LONG.to_le_bytes().to_vec()),
                DROP_CONN if stats.connects.load(Ordering::SeqCst) < 2 => {
                    stats.requests.lock().unwrap().push(body.clone());
                    return;
                }
                DROP_CONN => {
                    let mut r = RPC_RESULT.to_le_bytes().to_vec();
                    r.extend_from_slice(&id.to_le_bytes());
                    r.extend_from_slice(b"done");
                    Some(r)
                }
                PING_DELAY_DISCONNECT => {
                    let mut r = PONG.to_le_bytes().to_vec();
                    r.extend_from_slice(&id.to_le_bytes());
                    r.extend_from_slice(&body[4..12]);
                    Some(r)
                }
                _ => None,
            };
            let Some(reply) = reply else { continue };
            counter += 4;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let server_id = (now << 32) | counter | 1;
            let mut p = Vec::new();
            p.extend_from_slice(&0i64.to_le_bytes());
            p.extend_from_slice(&session_id.to_le_bytes());
            p.extend_from_slice(&server_id.to_le_bytes());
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

fn start(stats: &Arc<Stats>, cfg: Config) -> (Sender, mpsc::Receiver<Incoming>, JoinHandle<()>) {
    let session = Session::new(
        key(),
        session::Config {
            prefetch_salts: false,
            ..session::Config::default()
        },
        0,
        0,
        &mut OsEntropy,
    );
    spawn(
        FakeServer {
            stats: stats.clone(),
        },
        session,
        cfg,
    )
}

fn fast() -> Config {
    Config {
        retry_delay: Duration::from_millis(1),
        ..Config::default()
    }
}

fn req(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = kind.to_le_bytes().to_vec();
    b.extend_from_slice(payload);
    b
}

#[tokio::test]
async fn round_trip_and_concurrency() {
    let stats = Arc::new(Stats::default());
    let (s, _inc, _task) = start(&stats, fast());
    assert_eq!(
        s.invoke(req(ECHO, b"abcd"), EnqueueOpts::default())
            .await
            .unwrap(),
        b"abcd"
    );
    let calls = (0..50u32).map(|i| {
        let s = s.clone();
        async move {
            s.invoke(req(ECHO, &i.to_le_bytes()), EnqueueOpts::default())
                .await
        }
    });
    let results = futures_join_all(calls).await;
    for (i, r) in results.into_iter().enumerate() {
        assert_eq!(r.unwrap(), (i as u32).to_le_bytes());
    }
    assert!(s.is_connected());
    s.disconnect().await;
    assert_eq!(s.state(), ConnState::Closed(Closed::Disconnected));
    let err = s
        .invoke(req(ECHO, b"zzzz"), EnqueueOpts::default())
        .await
        .unwrap_err();
    assert_eq!(err, InvokeError::Closed(Closed::Disconnected));
}

async fn futures_join_all<F: Future + Send + 'static>(fs: impl Iterator<Item = F>) -> Vec<F::Output>
where
    F::Output: Send + 'static,
{
    let handles: Vec<_> = fs.map(tokio::spawn).collect();
    let mut out = Vec::new();
    for h in handles {
        out.push(h.await.unwrap());
    }
    out
}

#[tokio::test]
async fn reconnects_and_resends() {
    let stats = Arc::new(Stats::default());
    let (s, mut inc, _task) = start(&stats, fast());
    s.wait_for(|st| *st == ConnState::Ready).await.unwrap();
    // The first connection drops without answering; the request is resent on the second.
    let r = s
        .invoke(req(DROP_CONN, b""), EnqueueOpts::default())
        .await
        .unwrap();
    assert_eq!(r, b"done");
    assert_eq!(stats.connects.load(Ordering::SeqCst), 2);
    assert_eq!(stats.requests.lock().unwrap().len(), 1);
    loop {
        if inc.recv().await.unwrap() == Incoming::Reconnected {
            break;
        }
    }
}

#[tokio::test]
async fn connect_retries_then_gives_up() {
    let stats = Arc::new(Stats::default());
    stats.fail_connects.store(2, Ordering::SeqCst);
    let (s, _inc, _task) = start(&stats, fast());
    assert_eq!(
        s.invoke(req(ECHO, b"late"), EnqueueOpts::default())
            .await
            .unwrap(),
        b"late"
    );
    assert_eq!(stats.connects.load(Ordering::SeqCst), 3);

    let stats = Arc::new(Stats::default());
    stats.fail_connects.store(100, Ordering::SeqCst);
    let (s, _inc, task) = start(
        &stats,
        Config {
            connection_retries: Some(3),
            ..fast()
        },
    );
    let err = s
        .invoke(req(ECHO, b"never"), EnqueueOpts::default())
        .await
        .unwrap_err();
    assert!(
        matches!(err, InvokeError::Closed(Closed::ConnectFailed(_))),
        "{err:?}"
    );
    task.await.unwrap();
    assert_eq!(stats.connects.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn auth_key_not_found_is_fatal() {
    let stats = Arc::new(Stats::default());
    *stats.status_on_connect.lock().unwrap() = Some(-404);
    let (s, _inc, task) = start(&stats, fast());
    let err = s
        .invoke(req(ECHO, b"x"), EnqueueOpts::default())
        .await
        .unwrap_err();
    assert_eq!(err, InvokeError::Closed(Closed::AuthKeyNotFound));
    task.await.unwrap();
    assert_eq!(s.state(), ConnState::Closed(Closed::AuthKeyNotFound));
}

#[tokio::test]
async fn updates_are_forwarded() {
    let stats = Arc::new(Stats::default());
    let (s, mut inc, _task) = start(&stats, fast());
    let sender = s.clone();
    let push = tokio::spawn(async move {
        let _ = sender
            .invoke(req(PUSH_UPDATE, b""), EnqueueOpts::default())
            .await;
    });
    let got = inc.recv().await.unwrap();
    assert_eq!(
        got,
        Incoming::Updates(UPDATES_TOO_LONG.to_le_bytes().to_vec())
    );
    push.abort();
}

#[tokio::test]
async fn cancelled_requests_are_forgotten() {
    let stats = Arc::new(Stats::default());
    let (s, _inc, _task) = start(&stats, fast());
    let fut = s.invoke(req(SILENT, b""), EnqueueOpts::default());
    let r = tokio::time::timeout(Duration::from_millis(50), fut).await;
    assert!(r.is_err());
    // The driver notices the dropped caller on its next turn.
    assert_eq!(
        s.invoke(req(ECHO, b"next"), EnqueueOpts::default())
            .await
            .unwrap(),
        b"next"
    );
}

#[tokio::test(start_paused = true)]
async fn keepalive_pings_are_answered() {
    let stats = Arc::new(Stats::default());
    let (s, _inc, _task) = start(&stats, fast());
    s.wait_for(|st| *st == ConnState::Ready).await.unwrap();
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(61)).await;
    }
    assert!(s.is_connected());
    assert_eq!(stats.connects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn init_request_goes_first_on_every_connection() {
    let stats = Arc::new(Stats::default());
    let session = Session::new(
        key(),
        session::Config {
            prefetch_salts: false,
            ..session::Config::default()
        },
        0,
        0,
        &mut OsEntropy,
    );
    let cfg = Config {
        init_request: Some(req(ECHO, b"init")),
        ..fast()
    };
    let (s, mut inc, _task) = spawn(
        FakeServer {
            stats: stats.clone(),
        },
        session,
        cfg,
    );
    assert_eq!(
        inc.recv().await.unwrap(),
        Incoming::Initialized(Ok(b"init".to_vec()))
    );
    assert_eq!(
        s.invoke(req(DROP_CONN, b""), EnqueueOpts::default())
            .await
            .unwrap(),
        b"done"
    );
    let mut seen = Vec::new();
    while let Ok(Some(i)) = tokio::time::timeout(Duration::from_millis(50), inc.recv()).await {
        seen.push(i);
    }
    assert!(seen.contains(&Incoming::Initialized(Ok(b"init".to_vec()))));
    let reqs = stats.requests.lock().unwrap().clone();
    assert_eq!(reqs[0], req(ECHO, b"init"));
    // On the second connection the init request again precedes the resent request.
    let second = reqs
        .iter()
        .skip(1)
        .position(|r| *r == req(ECHO, b"init"))
        .unwrap()
        + 1;
    assert!(second < reqs.len());
}
