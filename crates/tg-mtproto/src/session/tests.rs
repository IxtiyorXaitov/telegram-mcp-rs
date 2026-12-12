#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::struct_field_names,
    clippy::assertions_on_result_states
)]

use std::time::{Duration, Instant};

use tg_crypto::AuthKey;
use tg_crypto::mtp2::{self, Side};

use super::wire::{self, Reader};
use super::*;

const T0: i64 = 1_700_000_000;

struct Rng(u64);

impl Entropy for Rng {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            *b = self.0 as u8;
        }
    }
}

struct Harness {
    s: Session,
    rng: Rng,
    key: AuthKey,
    start: Instant,
    secs: i64,
    server_msg: i64,
}

#[derive(Debug, Clone)]
struct Msg {
    msg_id: i64,
    seq_no: i32,
    body: Vec<u8>,
}

#[derive(Debug)]
struct Packet {
    salt: i64,
    session_id: i64,
    outer: Msg,
    messages: Vec<Msg>,
}

fn key() -> AuthKey {
    let mut k = [0u8; 256];
    for (i, b) in k.iter_mut().enumerate() {
        *b = (i * 7 + 3) as u8;
    }
    AuthKey::from_bytes(k)
}

fn body(ctor: u32, extra: &[u8]) -> Vec<u8> {
    let mut b = ctor.to_le_bytes().to_vec();
    b.extend_from_slice(extra);
    b
}

fn rpc_result(req_msg_id: i64, result: &[u8]) -> Vec<u8> {
    let mut b = body(wire::RPC_RESULT, &req_msg_id.to_le_bytes());
    b.extend_from_slice(result);
    b
}

fn rpc_error(code: i32, message: &str) -> Vec<u8> {
    let mut b = body(wire::RPC_ERROR, &code.to_le_bytes());
    wire::put_tl_bytes(&mut b, message.as_bytes());
    b
}

impl Harness {
    fn new() -> Self {
        Self::with(Config {
            prefetch_salts: false,
            ..Config::default()
        })
    }

    fn with(cfg: Config) -> Self {
        let mut rng = Rng(1);
        let s = Session::new(key(), cfg, 0, 0x1111, &mut rng);
        Self {
            s,
            rng,
            key: key(),
            start: Instant::now(),
            secs: 0,
            server_msg: 0,
        }
    }

    fn now(&self) -> Now {
        Now {
            instant: self.start + Duration::from_secs(self.secs as u64),
            unix_nanos: (T0 + self.secs) * 1_000_000_000 + 250_000_000,
        }
    }

    fn advance(&mut self, secs: i64) {
        self.secs += secs;
    }

    fn transmit(&mut self) -> Option<Packet> {
        let now = self.now();
        let packet = self.s.poll_transmit(now, &mut self.rng)?;
        let plain = mtp2::decrypt_data_v2(&packet, &self.key, Side::Client).unwrap();
        let mut r = Reader::new(&plain, "test");
        let salt = r.i64().unwrap();
        let session_id = r.i64().unwrap();
        let msg_id = r.i64().unwrap();
        let seq_no = r.i32().unwrap();
        let len = r.i32().unwrap() as usize;
        let b = r.take(len).unwrap().to_vec();
        let outer = Msg {
            msg_id,
            seq_no,
            body: b.clone(),
        };
        let messages = if wire::peek_u32(&b) == Some(wire::MSG_CONTAINER) {
            wire::parse_container(&b[4..])
                .unwrap()
                .into_iter()
                .map(|m| Msg {
                    msg_id: m.msg_id,
                    seq_no: m.seq_no,
                    body: m.body.to_vec(),
                })
                .collect()
        } else {
            vec![outer.clone()]
        };
        Some(Packet {
            salt,
            session_id,
            outer,
            messages,
        })
    }

    fn next_server_id(&mut self) -> i64 {
        self.server_msg += 4;
        (((T0 + self.secs) << 32) | self.server_msg) | 1
    }

    fn deliver_as(&mut self, session_id: i64, msg_id: i64, seq_no: i32, body: &[u8]) {
        let mut plain = Vec::new();
        wire::put_i64(&mut plain, 0x2222);
        wire::put_i64(&mut plain, session_id);
        wire::put_i64(&mut plain, msg_id);
        wire::put_i32(&mut plain, seq_no);
        wire::put_i32(&mut plain, body.len() as i32);
        plain.extend_from_slice(body);
        let pad = vec![0xaa; mtp2::padding_len(plain.len())];
        let mut packet = mtp2::encrypt_data_v2(&plain, &pad, &self.key, Side::Server).unwrap();
        let now = self.now();
        self.s.on_packet(&mut packet, now, &mut self.rng);
    }

    fn deliver(&mut self, seq_no: i32, body: &[u8]) -> i64 {
        let id = self.next_server_id();
        let sid = self.s.session_id();
        self.deliver_as(sid, id, seq_no, body);
        id
    }

    fn events(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.s.poll_event()).collect()
    }
}

fn req(n: u8) -> Vec<u8> {
    vec![n, 0xa, 0xb, 0xc, 1, 2, 3, 4]
}

#[test]
fn single_request_is_not_wrapped() {
    let mut h = Harness::new();
    h.s.enqueue(req(1), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    assert_eq!(p.salt, 0x1111);
    assert_eq!(p.session_id, h.s.session_id());
    assert_eq!(p.messages.len(), 1);
    assert_eq!(p.outer.body, req(1));
    assert_eq!(p.outer.seq_no, 1);
    assert_eq!(p.outer.msg_id >> 32, T0);
    assert!(h.transmit().is_none());
}

#[test]
fn several_requests_share_a_container() {
    let mut h = Harness::new();
    h.s.enqueue(req(1), EnqueueOpts::default());
    h.s.enqueue(req(2), EnqueueOpts::default());
    h.s.enqueue(
        req(3),
        EnqueueOpts {
            content_related: false,
            ..EnqueueOpts::default()
        },
    );
    let p = h.transmit().unwrap();
    assert_eq!(wire::peek_u32(&p.outer.body), Some(wire::MSG_CONTAINER));
    let seqs: Vec<i32> = p.messages.iter().map(|m| m.seq_no).collect();
    assert_eq!(seqs, [1, 3, 4]);
    assert_eq!(p.outer.seq_no, 4);
    assert!(p.messages.iter().all(|m| m.msg_id < p.outer.msg_id));
    // The non-content-related one is done once written.
    let ev = h.events();
    assert!(matches!(&ev[..], [Event::Response { id: ReqId(2), result: Ok(b) }] if b.is_empty()));
}

#[test]
fn result_error_and_gzip() {
    let mut h = Harness::new();
    let a = h.s.enqueue(req(1), EnqueueOpts::default());
    let b = h.s.enqueue(req(2), EnqueueOpts::default());
    let c = h.s.enqueue(req(3), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    let ids: Vec<i64> = p.messages.iter().map(|m| m.msg_id).collect();

    h.deliver(1, &rpc_result(ids[0], &[9, 9, 9, 9]));
    h.deliver(3, &rpc_result(ids[1], &rpc_error(420, "FLOOD_WAIT_3")));
    let big = vec![5u8; 2000];
    let packed = wire::gzip_if_smaller(&big).unwrap();
    h.deliver(5, &rpc_result(ids[2], &packed));

    let ev = h.events();
    assert_eq!(
        ev[0],
        Event::Response {
            id: a,
            result: Ok(vec![9, 9, 9, 9])
        }
    );
    assert_eq!(
        ev[1],
        Event::Response {
            id: b,
            result: Err(InvocationError::Rpc {
                code: 420,
                message: "FLOOD_WAIT_3".into(),
                caused_by: Some(u32::from_le_bytes([2, 0xa, 0xb, 0xc])),
            }),
        }
    );
    assert_eq!(
        ev[2],
        Event::Response {
            id: c,
            result: Ok(big)
        }
    );
    assert_eq!(h.s.pending(), 0);

    // Three content-related messages to ack; under the threshold, so wait for the delay.
    assert!(h.transmit().is_none());
    h.advance(5);
    let p = h.transmit().unwrap();
    let mut r = Reader::new(&p.outer.body, "ack");
    assert_eq!(r.u32().unwrap(), wire::MSGS_ACK);
    assert_eq!(r.long_vector(100).unwrap().len(), 3);
    assert_eq!(p.outer.seq_no % 2, 0);
}

#[test]
fn acks_ride_along_with_requests() {
    let mut h = Harness::new();
    h.deliver(1, &body(0x74ae_4240, &[0; 4]));
    assert!(matches!(&h.events()[..], [Event::Updates(_)]));
    h.s.enqueue(req(1), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    assert_eq!(p.messages.len(), 2);
    assert_eq!(wire::peek_u32(&p.messages[0].body), Some(wire::MSGS_ACK));
}

#[test]
fn bad_server_salt_resends_with_new_salt() {
    let mut h = Harness::with(Config::default());
    let a = h.s.enqueue(req(1), EnqueueOpts::default());
    let p1 = h.transmit().unwrap();
    let mut b = body(wire::BAD_SERVER_SALT, &p1.outer.msg_id.to_le_bytes());
    b.extend_from_slice(&1i32.to_le_bytes());
    b.extend_from_slice(&48i32.to_le_bytes());
    b.extend_from_slice(&0x7777i64.to_le_bytes());
    h.deliver(0, &b);
    assert_eq!(h.events(), [Event::SaltChanged(0x7777)]);
    let p2 = h.transmit().unwrap();
    assert_eq!(p2.salt, 0x7777);
    // A future-salts request rides along now that only one salt is known.
    let resent = p2.messages.iter().find(|m| m.body == req(1)).unwrap();
    assert!(resent.msg_id > p1.outer.msg_id);
    h.deliver(1, &rpc_result(resent.msg_id, &[1, 2, 3, 4]));
    assert_eq!(
        h.events(),
        [Event::Response {
            id: a,
            result: Ok(vec![1, 2, 3, 4])
        }]
    );
}

fn bad_msg(bad_msg_id: i64, code: i32) -> Vec<u8> {
    let mut b = body(wire::BAD_MSG_NOTIFICATION, &bad_msg_id.to_le_bytes());
    b.extend_from_slice(&1i32.to_le_bytes());
    b.extend_from_slice(&code.to_le_bytes());
    b
}

#[test]
fn bad_msg_16_fixes_the_clock() {
    let mut h = Harness::new();
    h.s.enqueue(req(1), EnqueueOpts::default());
    let p1 = h.transmit().unwrap();
    // The server is 100 s ahead.
    h.secs += 100;
    let id = h.next_server_id();
    h.secs -= 100;
    let sid = h.s.session_id();
    h.deliver_as(sid, id, 0, &bad_msg(p1.outer.msg_id, 16));
    assert_eq!(h.events(), [Event::TimeOffsetChanged(100)]);
    let p2 = h.transmit().unwrap();
    assert_eq!(p2.outer.body, req(1));
    assert_eq!(p2.outer.msg_id >> 32, T0 + 100);
}

#[test]
fn bad_msg_32_starts_a_new_session() {
    let mut h = Harness::new();
    h.s.enqueue(req(1), EnqueueOpts::default());
    h.s.enqueue(req(2), EnqueueOpts::default());
    let p1 = h.transmit().unwrap();
    let old = h.s.session_id();
    h.deliver(0, &bad_msg(p1.messages[0].msg_id, 32));
    assert_ne!(h.s.session_id(), old);
    let p2 = h.transmit().unwrap();
    assert_eq!(p2.session_id, h.s.session_id());
    let bodies: Vec<&[u8]> = p2.messages.iter().map(|m| &m.body[..]).collect();
    assert!(bodies.contains(&&req(1)[..]) && bodies.contains(&&req(2)[..]));
    assert_eq!(
        p2.messages
            .iter()
            .map(|m| m.seq_no)
            .filter(|s| s % 2 == 1)
            .min(),
        Some(1)
    );
}

#[test]
fn bad_msg_20_is_retried_once() {
    let mut h = Harness::new();
    let a = h.s.enqueue(req(1), EnqueueOpts::default());
    let p1 = h.transmit().unwrap();
    h.deliver(0, &bad_msg(p1.outer.msg_id, 20));
    assert_eq!(h.events(), []);
    let p2 = h.transmit().unwrap();
    h.deliver(0, &bad_msg(p2.messages.last().unwrap().msg_id, 20));
    let ev = h.events();
    assert!(ev.contains(&Event::Response {
        id: a,
        result: Err(InvocationError::BadMessage { code: 20 })
    }));
}

#[test]
fn other_bad_msg_codes_fail() {
    let mut h = Harness::new();
    let a = h.s.enqueue(req(1), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    h.deliver(0, &bad_msg(p.outer.msg_id, 64));
    assert_eq!(
        h.events(),
        [Event::Response {
            id: a,
            result: Err(InvocationError::BadMessage { code: 64 })
        }]
    );
}

#[test]
fn container_with_new_session_and_updates() {
    let mut h = Harness::new();
    let mut inner = Vec::new();
    let id1 = h.next_server_id();
    let ns = {
        let mut b = body(wire::NEW_SESSION_CREATED, &42i64.to_le_bytes());
        b.extend_from_slice(&7i64.to_le_bytes());
        b.extend_from_slice(&0x5555i64.to_le_bytes());
        b
    };
    wire::put_i64(&mut inner, id1);
    wire::put_i32(&mut inner, 1);
    wire::put_i32(&mut inner, ns.len() as i32);
    inner.extend_from_slice(&ns);
    let id2 = h.next_server_id();
    let upd = body(0x78d4_dec1, &[0; 8]);
    wire::put_i64(&mut inner, id2);
    wire::put_i32(&mut inner, 3);
    wire::put_i32(&mut inner, upd.len() as i32);
    inner.extend_from_slice(&upd);
    let mut c = body(wire::MSG_CONTAINER, &2i32.to_le_bytes());
    c.extend_from_slice(&inner);
    h.deliver(0, &c);
    assert_eq!(
        h.events(),
        [
            Event::SaltChanged(0x5555),
            Event::NewSession { first_msg_id: 42 },
            Event::Updates(upd.clone())
        ]
    );
    h.advance(5);
    let p = h.transmit().unwrap();
    let mut r = Reader::new(&p.outer.body, "ack");
    r.u32().unwrap();
    assert_eq!(r.long_vector(10).unwrap(), [id1, id2]);
}

#[test]
fn invalid_messages_are_dropped() {
    let mut h = Harness::new();
    let upd = body(0xe317_af7e, &[]);
    // Duplicate.
    let id = h.deliver(1, &upd);
    let sid = h.s.session_id();
    h.deliver_as(sid, id, 1, &upd);
    assert_eq!(h.events().len(), 1);
    // Wrong session, even id, too old, too new.
    let id = h.next_server_id();
    h.deliver_as(sid ^ 1, id, 1, &upd);
    h.deliver_as(sid, id & !1, 1, &upd);
    h.deliver_as(sid, ((T0 - 301) << 32) | 1, 1, &upd);
    h.deliver_as(sid, ((T0 + 31) << 32) | 1, 1, &upd);
    assert_eq!(h.events(), []);
    // Garbage.
    let now = h.now();
    let mut junk = vec![0u8; 80];
    h.s.on_packet(&mut junk, now, &mut h.rng);
    assert_eq!(h.events(), []);
    for _ in 0..5 {
        let mut junk = vec![0u8; 80];
        h.s.on_packet(&mut junk, now, &mut h.rng);
    }
    assert_eq!(
        h.events(),
        [Event::Reconnect(ReconnectReason::TooManyInvalid)]
    );
}

#[test]
fn transport_status() {
    let mut h = Harness::new();
    let now = h.now();
    let mut p = (-404i32).to_le_bytes();
    h.s.on_packet(&mut p, now, &mut h.rng);
    assert_eq!(
        h.events(),
        [Event::Transport(TransportStatus::AuthKeyNotFound)]
    );
}

#[test]
fn ping_and_timeout() {
    let mut h = Harness::new();
    let now = h.now();
    h.s.on_tick(now, &mut h.rng);
    assert!(h.transmit().is_none());
    assert_eq!(h.s.next_deadline(), Some(h.start + Duration::from_secs(60)));
    h.advance(60);
    let now = h.now();
    h.s.on_tick(now, &mut h.rng);
    let p = h.transmit().unwrap();
    let ping = p
        .messages
        .iter()
        .find(|m| wire::peek_u32(&m.body) == Some(wire::PING_DELAY_DISCONNECT));
    let ping = ping.unwrap().clone();
    let mut pong = body(wire::PONG, &ping.msg_id.to_le_bytes());
    pong.extend_from_slice(&ping.body[4..12]);
    h.deliver(0, &pong);
    assert_eq!(h.events(), []);
    assert_eq!(h.s.pending(), 0);

    h.advance(60);
    let now = h.now();
    h.s.on_tick(now, &mut h.rng);
    h.transmit().unwrap();
    h.advance(60);
    let now = h.now();
    h.s.on_tick(now, &mut h.rng);
    assert_eq!(h.events(), [Event::Reconnect(ReconnectReason::PingTimeout)]);
}

#[test]
fn reconnect_resends_in_order() {
    let mut h = Harness::new();
    h.s.enqueue(req(1), EnqueueOpts::default());
    h.s.enqueue(req(2), EnqueueOpts::default());
    let p1 = h.transmit().unwrap();
    h.s.enqueue(req(3), EnqueueOpts::default());
    let old = h.s.session_id();
    h.s.on_connection_lost(&mut h.rng);
    assert_ne!(h.s.session_id(), old);
    let p2 = h.transmit().unwrap();
    let bodies: Vec<Vec<u8>> = p2.messages.iter().map(|m| m.body.clone()).collect();
    assert_eq!(bodies, [req(1), req(2), req(3)]);
    assert!(p2.messages[0].msg_id > p1.outer.msg_id);
}

#[test]
fn cancel() {
    let mut h = Harness::new();
    let a = h.s.enqueue(req(1), EnqueueOpts::default());
    h.s.cancel(a);
    assert!(h.transmit().is_none());
    let b = h.s.enqueue(req(2), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    h.s.cancel(b);
    h.deliver(1, &rpc_result(p.outer.msg_id, &[1, 1, 1, 1]));
    assert_eq!(h.events(), []);
    assert_eq!(h.s.pending(), 0);
}

#[test]
fn oversized_request_fails_alone() {
    let mut h = Harness::new();
    let mut cfg_body = vec![0u8; MAX_TEST_BODY];
    cfg_body[0] = 1;
    let a = h.s.enqueue(
        cfg_body,
        EnqueueOpts {
            gzip: false,
            ..EnqueueOpts::default()
        },
    );
    let b = h.s.enqueue(req(2), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    assert_eq!(p.outer.body, req(2));
    let ev = h.events();
    assert_eq!(
        ev,
        [Event::Response {
            id: a,
            result: Err(InvocationError::TooBig { len: MAX_TEST_BODY })
        }]
    );
    let _ = b;
}

const MAX_TEST_BODY: usize = 1_044_448;

#[test]
fn big_requests_are_split_across_packets() {
    let mut h = Harness::new();
    let half = vec![3u8; 600_000];
    h.s.enqueue(
        half.clone(),
        EnqueueOpts {
            gzip: false,
            ..EnqueueOpts::default()
        },
    );
    h.s.enqueue(
        half.clone(),
        EnqueueOpts {
            gzip: false,
            ..EnqueueOpts::default()
        },
    );
    assert_eq!(h.transmit().unwrap().messages.len(), 1);
    assert_eq!(h.transmit().unwrap().messages.len(), 1);
}

#[test]
fn large_bodies_are_gzipped() {
    let mut h = Harness::new();
    h.s.enqueue(vec![0u8; 4096], EnqueueOpts::default());
    let p = h.transmit().unwrap();
    assert_eq!(wire::peek_u32(&p.outer.body), Some(wire::GZIP_PACKED));
}

#[test]
fn future_salts_are_fetched_and_rotated() {
    let mut h = Harness::with(Config::default());
    h.s.enqueue(req(1), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    let get = p
        .messages
        .iter()
        .find(|m| wire::peek_u32(&m.body) == Some(wire::GET_FUTURE_SALTS));
    let get = get.unwrap().msg_id;
    let mut fs = body(wire::FUTURE_SALTS, &get.to_le_bytes());
    fs.extend_from_slice(&(T0 as i32).to_le_bytes());
    fs.extend_from_slice(&2i32.to_le_bytes());
    for (since, salt) in [(T0 - 10, 0xa1i64), (T0 + 1800, 0xa2)] {
        fs.extend_from_slice(&(since as i32).to_le_bytes());
        fs.extend_from_slice(&((since + 3600) as i32).to_le_bytes());
        fs.extend_from_slice(&salt.to_le_bytes());
    }
    h.deliver(0, &fs);
    assert_eq!(h.events(), [Event::SaltChanged(0xa1)]);
    assert_eq!(h.s.salt(), 0xa1);
    h.advance(1860);
    h.s.enqueue(req(2), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    assert_eq!(p.salt, 0xa2);
    // Only one salt left: fetch again.
    assert!(
        p.messages
            .iter()
            .any(|m| wire::peek_u32(&m.body) == Some(wire::GET_FUTURE_SALTS))
    );
}

#[test]
fn state_requests_are_answered() {
    let mut h = Harness::new();
    let known = h.deliver(1, &body(0xe317_af7e, &[]));
    h.events();
    let req_id = h.deliver(
        0,
        &wire::long_vector_message(wire::MSGS_STATE_REQ, &[known, 12345]),
    );
    let p = h.transmit().unwrap();
    let info = p
        .messages
        .iter()
        .find(|m| wire::peek_u32(&m.body) == Some(wire::MSGS_STATE_INFO));
    let mut r = Reader::new(&info.unwrap().body, "info");
    r.u32().unwrap();
    assert_eq!(r.i64().unwrap(), req_id);
    assert_eq!(r.tl_bytes().unwrap(), [4, 1]);
}

#[test]
fn detailed_info_requests_lost_answers() {
    let mut h = Harness::new();
    h.s.enqueue(req(1), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    let mut b = body(wire::MSG_DETAILED_INFO, &p.outer.msg_id.to_le_bytes());
    b.extend_from_slice(&999i64.to_le_bytes());
    b.extend_from_slice(&[0; 8]);
    h.deliver(0, &b);
    let p = h.transmit().unwrap();
    let mut r = Reader::new(&p.outer.body, "resend");
    assert_eq!(r.u32().unwrap(), wire::MSG_RESEND_REQ);
    assert_eq!(r.long_vector(1).unwrap(), [999]);
}

#[test]
fn ack_threshold_flushes_alone() {
    let mut h = Harness::with(Config {
        ack_threshold: 2,
        prefetch_salts: false,
        ..Config::default()
    });
    h.deliver(1, &body(0xe317_af7e, &[]));
    assert!(h.transmit().is_none());
    h.deliver(1, &body(0xe317_af7e, &[]));
    assert!(h.transmit().is_some());
}

#[test]
fn invoke_after_wraps_the_body() {
    let mut h = Harness::new();
    let a = h.s.enqueue(req(1), EnqueueOpts::default());
    h.s.enqueue(
        req(2),
        EnqueueOpts {
            after: Some(a),
            ..EnqueueOpts::default()
        },
    );
    let p = h.transmit().unwrap();
    let wrapped = &p.messages[1].body;
    let mut r = Reader::new(wrapped, "after");
    assert_eq!(r.u32().unwrap(), wire::INVOKE_AFTER_MSG);
    assert_eq!(r.i64().unwrap(), p.messages[0].msg_id);
    assert_eq!(r.rest(), req(2));
}

#[test]
fn logout_completes_on_ack() {
    let mut h = Harness::new();
    let a = h.s.enqueue(
        wire::AUTH_LOG_OUT.to_le_bytes().to_vec(),
        EnqueueOpts::default(),
    );
    let p = h.transmit().unwrap();
    h.deliver(
        0,
        &wire::long_vector_message(wire::MSGS_ACK, &[p.outer.msg_id]),
    );
    let ev = h.events();
    assert!(matches!(&ev[..], [Event::Response { id, result: Ok(_) }] if *id == a));
}

#[test]
fn shutdown_fails_everything() {
    let mut h = Harness::new();
    let a = h.s.enqueue(req(1), EnqueueOpts::default());
    h.transmit();
    let b = h.s.enqueue(req(2), EnqueueOpts::default());
    h.s.shutdown();
    let mut ev = h.events();
    ev.sort_by_key(|e| match e {
        Event::Response { id, .. } => *id,
        _ => ReqId(u64::MAX),
    });
    assert_eq!(
        ev,
        [
            Event::Response {
                id: a,
                result: Err(InvocationError::Dropped)
            },
            Event::Response {
                id: b,
                result: Err(InvocationError::Dropped)
            },
        ]
    );
}

#[test]
fn gate_holds_back_everything_else() {
    let mut h = Harness::new();
    h.s.enqueue(req(1), EnqueueOpts::default());
    let g = h.s.enqueue_gate(req(9), EnqueueOpts::default());
    h.s.enqueue(req(2), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    assert_eq!(p.outer.body, req(9));
    assert!(h.transmit().is_none());
    h.deliver(1, &rpc_result(p.outer.msg_id, &[7, 7, 7, 7]));
    assert_eq!(
        h.events(),
        [Event::Response {
            id: g,
            result: Ok(vec![7, 7, 7, 7])
        }]
    );
    let p = h.transmit().unwrap();
    let bodies: Vec<Vec<u8>> = p.messages.iter().map(|m| m.body.clone()).collect();
    assert_eq!(bodies[bodies.len() - 2..], [req(1), req(2)]);
}

#[test]
fn gate_is_dropped_on_reconnect() {
    let mut h = Harness::new();
    h.s.enqueue_gate(req(9), EnqueueOpts::default());
    h.s.enqueue(req(1), EnqueueOpts::default());
    h.transmit().unwrap();
    h.s.on_connection_lost(&mut h.rng);
    h.s.enqueue_gate(req(8), EnqueueOpts::default());
    let p = h.transmit().unwrap();
    assert_eq!(p.outer.body, req(8));
    assert_eq!(h.s.pending(), 2);
}
