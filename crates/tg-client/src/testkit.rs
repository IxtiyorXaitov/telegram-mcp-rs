//! A scripted Telegram server for tests of the high-level API: every request body goes to a
//! closure that returns the serialized answer.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::unused_async_trait_impl
)]

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tg_crypto::AuthKey;
use tg_crypto::mtp2::{self, Side};
use tg_mtsender::{Connect, Frame, FrameRead, FrameWrite};
use tg_net::DcEnvironment;
use tl_api::types;
use tokio::sync::mpsc;

use crate::client::{Client, ClientConfig, DcAuth, Network, Store};
use crate::store::SessionStore;

const RPC_RESULT: u32 = 0xf35c_6d01;
const RPC_ERROR: u32 = 0x2144_ca19;
const MSG_CONTAINER: u32 = 0x73f1_f8dc;
const INVOKE_WITH_LAYER: u32 = 0xda9b_0d0d;

/// What the server answers.
pub(crate) enum Reply {
    /// Serialized result.
    Ok(Vec<u8>),
    /// `rpc_error`.
    Err(i32, &'static str),
}

pub(crate) type Responder = Arc<dyn Fn(&[u8]) -> Reply + Send + Sync>;

fn key() -> [u8; 256] {
    let mut k = [0u8; 256];
    for (i, b) in k.iter_mut().enumerate() {
        *b = (i * 13 + 5) as u8;
    }
    k
}

pub(crate) struct Read(mpsc::Receiver<Frame>);
pub(crate) struct Write(mpsc::Sender<Vec<u8>>);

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
pub(crate) struct Dc(Responder);

impl Connect for Dc {
    type Read = Read;
    type Write = Write;

    async fn connect(&self) -> io::Result<(Read, Write)> {
        let (to_client, from_server) = mpsc::channel(64);
        let (to_server, from_client) = mpsc::channel(64);
        tokio::spawn(serve(Arc::clone(&self.0), from_client, to_client));
        Ok((Read(from_server), Write(to_server)))
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn i64_at(b: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn tl_string(out: &mut Vec<u8>, s: &[u8]) {
    let start = out.len();
    out.push(s.len() as u8);
    out.extend_from_slice(s);
    while !(out.len() - start).is_multiple_of(4) {
        out.push(0);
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
            let ctor = u32_at(&body, 0);
            // Only requests get answers (acks, pings and the like are ignored).
            let answer = if ctor == INVOKE_WITH_LAYER {
                Reply::Ok(vec![0, 0, 0, 0])
            } else if ctor == 0x62d6_b459 || ctor == 0x7abe_77ec || ctor == 0xf342_7b8c {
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
                    while !reply.len().is_multiple_of(4) {
                        reply.push(0);
                    }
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
    let store = SessionStore::new(Arc::new(tg_session::Store::memory()), DcEnvironment::Test);
    store
        .save_auth(
            2,
            DcAuth {
                auth_key: key(),
                time_offset: 0,
                salt: 0,
            },
        )
        .await;
    store.save_home_dc(2).await;
    let mut cfg = ClientConfig::new(1);
    cfg.session.prefetch_salts = false;
    cfg.sender.retry_delay = Duration::from_millis(1);
    cfg.sender.connection_retries = Some(1);
    let (client, _updates) = Client::connect(cfg, Net(responder), store).await.unwrap();
    client.set_authorized(true);
    (client, log)
}

/// A plain text message with the given id (also used as its date).
pub(crate) fn message(id: i32, peer: tl_api::enums::Peer) -> tl_api::enums::Message {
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
