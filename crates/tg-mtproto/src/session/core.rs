//! The session state machine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use tg_crypto::AuthKey;
use tg_crypto::mtp2::{self, Side};

use super::msgid::{MsgIds, SeqNo};
use super::wire::{self, Reader, WireError};
use super::{
    Config, EnqueueOpts, Entropy, Event, FutureSalt, InvocationError, Now, ReconnectReason, ReqId,
    TransportStatus,
};

/// Largest payload of one packet (`msg_container` contents), as used by Telegram clients.
const MAX_PAYLOAD: usize = 1_044_448;
/// Messages per container.
const MAX_MESSAGES: usize = 100;
/// `msg_id`, `seqno`, `bytes` of an inner message.
const MESSAGE_HEADER: usize = 16;
/// Ids per `msgs_ack` / `msg_resend_req`.
const MAX_IDS: usize = 8192;
/// Remembered incoming ids, for duplicate detection.
const RECENT_IN: usize = 500;
/// Remembered untracked outgoing messages (acks, state info) that a bad salt may force us to resend.
const RECENT_UNTRACKED: usize = 10;
/// Invalid packets in a row before asking for a reconnect.
const MAX_CONSECUTIVE_IGNORED: u32 = 10;
/// Switch to the next future salt this long after it becomes valid.
const SALT_USE_DELAY: i64 = 60;
/// Server messages older or newer than this (seconds) are dropped.
const MAX_AGE: i64 = 300;
const MAX_SKEW: i64 = 30;
/// Containers inside gzip inside containers: allow one level of each.
const MAX_DEPTH: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    User,
    Ping { ping_id: i64 },
    FutureSalts,
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    msg_id: i64,
    container_id: i64,
}

#[derive(Debug)]
struct Req {
    body: Vec<u8>,
    opts: EnqueueOpts,
    kind: Kind,
    sent: Option<Sent>,
    cancelled: bool,
    retried_too_old: bool,
}

#[derive(Debug)]
struct Untracked {
    msg_id: i64,
    container_id: i64,
    body: Vec<u8>,
}

/// MTProto session over one auth key. See the [module docs](super).
#[derive(Debug)]
#[allow(clippy::struct_field_names)]
pub struct Session {
    cfg: Config,
    auth_key: AuthKey,
    session_id: i64,
    ids: MsgIds,
    seq: SeqNo,
    /// Sorted by `valid_since` descending; the last one is in use.
    salts: Vec<FutureSalt>,

    next_req: u64,
    queue: VecDeque<ReqId>,
    reqs: HashMap<ReqId, Req>,
    by_msg_id: HashMap<i64, ReqId>,
    /// Non-content-related bodies waiting to be sent (state info, resend requests).
    raw_out: VecDeque<Vec<u8>>,
    recent_untracked: VecDeque<Untracked>,

    pending_ack: Vec<i64>,
    ack_since: Option<Instant>,
    recent_in: VecDeque<i64>,
    recent_in_set: HashSet<i64>,
    ignored: u32,
    received_any: bool,

    ping: Option<ReqId>,
    /// While set, nothing but this request is sent until it is answered.
    gate: Option<ReqId>,
    next_ping: Option<Instant>,
    salts_in_flight: Option<ReqId>,

    events: VecDeque<Event>,
    plain: Vec<u8>,
}

impl Session {
    /// A new session over `auth_key`, starting with `salt` and the persisted clock offset.
    pub fn new(
        auth_key: AuthKey,
        cfg: Config,
        time_offset: i32,
        salt: i64,
        rng: &mut impl Entropy,
    ) -> Self {
        Self {
            cfg,
            auth_key,
            session_id: random_i64(rng),
            ids: MsgIds::new(time_offset),
            seq: SeqNo::default(),
            salts: vec![FutureSalt {
                valid_since: 0,
                valid_until: i32::MAX,
                salt,
            }],
            next_req: 0,
            queue: VecDeque::new(),
            reqs: HashMap::new(),
            by_msg_id: HashMap::new(),
            raw_out: VecDeque::new(),
            recent_untracked: VecDeque::new(),
            pending_ack: Vec::new(),
            ack_since: None,
            recent_in: VecDeque::with_capacity(RECENT_IN),
            recent_in_set: HashSet::with_capacity(RECENT_IN),
            ignored: 0,
            received_any: false,
            ping: None,
            gate: None,
            next_ping: None,
            salts_in_flight: None,
            events: VecDeque::new(),
            plain: Vec::new(),
        }
    }

    /// Current session id.
    #[must_use]
    pub const fn session_id(&self) -> i64 {
        self.session_id
    }

    /// Salt currently in use.
    #[must_use]
    pub fn salt(&self) -> i64 {
        self.salts.last().map_or(0, |s| s.salt)
    }

    /// Known salts, newest first.
    #[must_use]
    pub fn salts(&self) -> &[FutureSalt] {
        &self.salts
    }

    /// Seconds to add to the local clock to get server time.
    #[must_use]
    pub const fn time_offset(&self) -> i32 {
        self.ids.time_offset
    }

    /// The auth key.
    #[must_use]
    pub const fn auth_key(&self) -> &AuthKey {
        &self.auth_key
    }

    /// Number of requests waiting to be sent or answered.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.reqs
            .values()
            .filter(|r| r.kind == Kind::User && !r.cancelled)
            .count()
    }

    // ---------------------------------------------------------------------------------------
    // Inputs
    // ---------------------------------------------------------------------------------------

    /// Queues a serialized request.
    pub fn enqueue(&mut self, body: Vec<u8>, opts: EnqueueOpts) -> ReqId {
        self.push(body, opts, Kind::User)
    }

    fn push(&mut self, body: Vec<u8>, opts: EnqueueOpts, kind: Kind) -> ReqId {
        let id = ReqId(self.next_req);
        self.next_req = self.next_req.wrapping_add(1);
        self.reqs.insert(
            id,
            Req {
                body,
                opts,
                kind,
                sent: None,
                cancelled: false,
                retried_too_old: false,
            },
        );
        self.queue.push_back(id);
        id
    }

    /// Queues a request that must be answered before anything else is sent, such as
    /// `invokeWithLayer(initConnection(...))` at the start of every connection.
    ///
    /// It goes ahead of everything already queued. A new gate replaces an older one.
    pub fn enqueue_gate(&mut self, body: Vec<u8>, opts: EnqueueOpts) -> ReqId {
        if let Some(old) = self.gate.take() {
            self.cancel(old);
        }
        let id = self.push(body, opts, Kind::User);
        self.queue.retain(|q| *q != id);
        self.queue.push_front(id);
        self.gate = Some(id);
        id
    }

    /// Forgets a request. If it was already sent its answer is still acknowledged, then dropped.
    pub fn cancel(&mut self, id: ReqId) {
        let Some(req) = self.reqs.get_mut(&id) else {
            return;
        };
        if self.gate == Some(id) && req.sent.is_none() {
            self.gate = None;
        }
        if req.sent.is_some() {
            req.cancelled = true;
        } else {
            self.reqs.remove(&id);
            self.queue.retain(|q| *q != id);
        }
    }

    /// Handles a 4-byte transport status frame.
    pub fn on_transport_status(&mut self, code: i32) {
        self.events
            .push_back(Event::Transport(TransportStatus::from_code(code)));
    }

    /// Handles one encrypted packet (already unframed by the transport). Decrypts in place.
    pub fn on_packet(&mut self, packet: &mut [u8], now: Now, rng: &mut impl Entropy) {
        if let Ok(b) = <[u8; 4]>::try_from(&*packet) {
            self.on_transport_status(i32::from_le_bytes(b));
            return;
        }
        let plain = match mtp2::decrypt_data_v2_in_place(packet, &self.auth_key, Side::Server) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "dropping packet that failed decryption");
                self.note_ignored();
                return;
            }
        };
        let mut r = Reader::new(plain, "message");
        let header = (|| -> Result<_, WireError> {
            let _salt = r.i64()?;
            let session_id = r.i64()?;
            let msg_id = r.i64()?;
            let seq_no = r.i32()?;
            let len = usize::try_from(r.i32()?).map_err(|_| WireError { what: "message" })?;
            Ok((session_id, msg_id, seq_no, r.take(len)?))
        })();
        let Ok((session_id, msg_id, seq_no, body)) = header else {
            self.note_ignored();
            return;
        };
        if session_id != self.session_id {
            tracing::warn!("dropping message for another session");
            self.note_ignored();
            return;
        }
        if msg_id & 1 == 0 {
            tracing::warn!(msg_id, "dropping server message with an even id");
            self.note_ignored();
            return;
        }
        if self.recent_in_set.contains(&msg_id) {
            // The server resends when our ack was lost; ack again and move on.
            tracing::debug!(msg_id, "duplicate message");
            if seq_no & 1 == 1 {
                self.ack(msg_id, now);
            }
            return;
        }
        let ctor = wire::peek_u32(body);
        let exempt = matches!(
            ctor,
            Some(wire::BAD_SERVER_SALT | wire::BAD_MSG_NOTIFICATION)
        );
        if !exempt {
            let delta = self
                .ids
                .server_secs(now.unix_nanos)
                .saturating_sub(msg_id >> 32);
            if !(-MAX_SKEW..=MAX_AGE).contains(&delta) {
                tracing::warn!(msg_id, delta, "dropping message outside the time window");
                self.note_ignored();
                return;
            }
        }
        self.remember_in(msg_id);
        self.ignored = 0;
        if !self.received_any && ctor == Some(wire::BAD_SERVER_SALT) && self.ids.time_offset == 0 {
            self.correct_time(msg_id, now, rng);
        }
        self.received_any = true;
        let body = body.to_vec();
        self.handle(msg_id, seq_no, &body, now, rng, 0);
    }

    /// The connection dropped: start a new session and resend everything unanswered.
    pub fn on_connection_lost(&mut self, rng: &mut impl Entropy) {
        self.new_session(rng);
        self.pending_ack.clear();
        self.ack_since = None;
        self.raw_out.clear();
        self.recent_untracked.clear();
        self.recent_in.clear();
        self.recent_in_set.clear();
        self.ignored = 0;
        self.received_any = false;
        let internal: Vec<ReqId> = self
            .reqs
            .iter()
            .filter(|(_, r)| r.kind != Kind::User || r.cancelled)
            .map(|(id, _)| *id)
            .collect();
        for id in internal {
            self.reqs.remove(&id);
        }
        self.queue.retain(|id| self.reqs.contains_key(id));
        self.ping = None;
        self.next_ping = None;
        self.salts_in_flight = None;
        if let Some(gate) = self.gate.take() {
            self.reqs.remove(&gate);
            self.queue.retain(|q| *q != gate);
        }
        let in_flight: Vec<ReqId> = self
            .reqs
            .iter()
            .filter(|(_, r)| r.sent.is_some())
            .map(|(id, _)| *id)
            .collect();
        self.requeue(in_flight);
    }

    /// Runs timers: keepalive pings, ack flushing (via [`Self::poll_transmit`]).
    pub fn on_tick(&mut self, now: Now, rng: &mut impl Entropy) {
        let due = *self
            .next_ping
            .get_or_insert(later(now.instant, self.cfg.ping_interval));
        if now.instant < due {
            return;
        }
        self.next_ping = Some(later(now.instant, self.cfg.ping_interval));
        if let Some(prev) = self.ping.take()
            && self.reqs.contains_key(&prev)
        {
            self.reqs.remove(&prev);
            self.queue.retain(|q| *q != prev);
            self.events
                .push_back(Event::Reconnect(ReconnectReason::PingTimeout));
            return;
        }
        let ping_id = random_i64(rng);
        let mut body = Vec::with_capacity(16);
        wire::put_u32(&mut body, wire::PING_DELAY_DISCONNECT);
        wire::put_i64(&mut body, ping_id);
        wire::put_i32(&mut body, self.cfg.ping_disconnect_delay);
        let id = self.push(body, EnqueueOpts::default(), Kind::Ping { ping_id });
        self.ping = Some(id);
    }

    /// When [`Self::on_tick`] or [`Self::poll_transmit`] next has work to do.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        let ack = self.ack_since.map(|t| later(t, self.cfg.ack_delay));
        match (self.next_ping, ack) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Fails every request with [`InvocationError::Dropped`].
    pub fn shutdown(&mut self) {
        let ids: Vec<ReqId> = self.reqs.keys().copied().collect();
        for id in ids {
            self.finish(id, Err(InvocationError::Dropped));
        }
        self.queue.clear();
        self.by_msg_id.clear();
    }

    // ---------------------------------------------------------------------------------------
    // Outputs
    // ---------------------------------------------------------------------------------------

    /// Next event for the driver.
    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// Packs queued messages into one encrypted packet, if there is anything to send.
    ///
    /// The packet still needs transport framing. Everything returned counts as sent: if the
    /// write fails the driver reports [`Self::on_connection_lost`] and it is resent.
    pub fn poll_transmit(&mut self, now: Now, rng: &mut impl Entropy) -> Option<Vec<u8>> {
        self.rotate_salts(now);
        let gate_waiting = self
            .gate
            .is_some_and(|g| self.reqs.get(&g).is_some_and(|r| r.sent.is_some()));
        if self.cfg.prefetch_salts
            && self.gate.is_none()
            && !self.queue.is_empty()
            && self.salts.len() == 1
            && self.salt() != 0
            && self.salts_in_flight.is_none()
        {
            let mut body = Vec::with_capacity(8);
            wire::put_u32(&mut body, wire::GET_FUTURE_SALTS);
            wire::put_i32(&mut body, 64);
            self.salts_in_flight = Some(self.push(body, EnqueueOpts::default(), Kind::FutureSalts));
        }
        let ack_due = !self.pending_ack.is_empty()
            && (self.pending_ack.len() >= self.cfg.ack_threshold
                || self
                    .ack_since
                    .is_some_and(|t| later(t, self.cfg.ack_delay) <= now.instant));
        if (self.queue.is_empty() || gate_waiting) && self.raw_out.is_empty() && !ack_due {
            return None;
        }

        let mut inner = Vec::new();
        let mut count = 0usize;
        let mut batch: Vec<ReqId> = Vec::new();
        let mut untracked: Vec<(i64, Vec<u8>)> = Vec::new();

        if !self.pending_ack.is_empty() {
            let take = self.pending_ack.len().min(MAX_IDS);
            let ids: Vec<i64> = self.pending_ack.drain(..take).collect();
            if self.pending_ack.is_empty() {
                self.ack_since = None;
            }
            let body = wire::long_vector_message(wire::MSGS_ACK, &ids);
            let msg_id = self.write_message(&mut inner, &body, false, now);
            count = count.saturating_add(1);
            untracked.push((msg_id, body));
        }
        while count < MAX_MESSAGES {
            let Some(body) = self.raw_out.front() else {
                break;
            };
            if inner
                .len()
                .saturating_add(body.len())
                .saturating_add(MESSAGE_HEADER)
                > MAX_PAYLOAD
            {
                break;
            }
            let body = self.raw_out.pop_front().unwrap_or_default();
            let msg_id = self.write_message(&mut inner, &body, false, now);
            count = count.saturating_add(1);
            untracked.push((msg_id, body));
        }
        while count < MAX_MESSAGES && !gate_waiting {
            let Some(id) = self.queue.pop_front() else {
                break;
            };
            let is_gate = self.gate == Some(id);
            let Some(body) = self.prepare_body(id) else {
                continue;
            };
            let size = body.len().saturating_add(MESSAGE_HEADER);
            if inner.len().saturating_add(size) > MAX_PAYLOAD {
                if count == 0 {
                    let len = body.len();
                    self.finish(id, Err(InvocationError::TooBig { len }));
                    continue;
                }
                self.queue.push_front(id);
                break;
            }
            let content = self.reqs.get(&id).is_some_and(|r| r.opts.content_related);
            let msg_id = self.write_message(&mut inner, &body, content, now);
            count = count.saturating_add(1);
            if let Some(req) = self.reqs.get_mut(&id) {
                req.sent = Some(Sent {
                    msg_id,
                    container_id: msg_id,
                });
            }
            self.by_msg_id.insert(msg_id, id);
            batch.push(id);
            if is_gate {
                break;
            }
        }
        if count == 0 {
            return None;
        }

        self.plain.clear();
        let salt = self.salt();
        wire::put_i64(&mut self.plain, salt);
        wire::put_i64(&mut self.plain, self.session_id);
        let container_id = if count == 1 {
            self.plain.extend_from_slice(&inner);
            None
        } else {
            let mut body = Vec::with_capacity(inner.len().saturating_add(8));
            wire::put_u32(&mut body, wire::MSG_CONTAINER);
            wire::put_i32(&mut body, i32::try_from(count).unwrap_or(i32::MAX));
            body.extend_from_slice(&inner);
            let mut header = Vec::with_capacity(body.len().saturating_add(MESSAGE_HEADER));
            let id = self.write_message(&mut header, &body, false, now);
            self.plain.extend_from_slice(&header);
            Some(id)
        };
        for id in &batch {
            if let Some(Sent { msg_id, .. }) = self.reqs.get(id).and_then(|r| r.sent)
                && let (Some(c), Some(req)) = (container_id, self.reqs.get_mut(id))
            {
                req.sent = Some(Sent {
                    msg_id,
                    container_id: c,
                });
            }
        }
        for (msg_id, body) in untracked {
            if self.recent_untracked.len() >= RECENT_UNTRACKED {
                self.recent_untracked.pop_front();
            }
            self.recent_untracked.push_back(Untracked {
                msg_id,
                container_id: container_id.unwrap_or(msg_id),
                body,
            });
        }
        // Requests that expect no answer are done once written.
        for id in batch {
            if self.reqs.get(&id).is_some_and(|r| !r.opts.content_related) {
                if let Some(Sent { msg_id, .. }) = self.reqs.get(&id).and_then(|r| r.sent) {
                    self.by_msg_id.remove(&msg_id);
                }
                self.finish(id, Ok(Vec::new()));
            }
        }

        let pad_len = mtp2::padding_len(self.plain.len());
        let mut padding = [0u8; 32];
        let padding = padding.get_mut(..pad_len).unwrap_or_default();
        rng.fill(padding);
        let mut out = Vec::new();
        match mtp2::encrypt_data_v2_into(
            &self.plain,
            padding,
            &self.auth_key,
            Side::Client,
            &mut out,
        ) {
            Ok(()) => Some(out),
            Err(e) => {
                // Only reachable with an invalid padding length, which padding_len rules out.
                tracing::error!(error = %e, "failed to encrypt packet");
                None
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Internals
    // ---------------------------------------------------------------------------------------

    fn prepare_body(&self, id: ReqId) -> Option<Vec<u8>> {
        let req = self.reqs.get(&id)?;
        let after = req
            .opts
            .after
            .and_then(|a| self.reqs.get(&a))
            .and_then(|a| a.sent)
            .map(|s| s.msg_id);
        let mut body = match after {
            Some(after_id) => {
                let mut b = Vec::with_capacity(req.body.len().saturating_add(12));
                wire::put_u32(&mut b, wire::INVOKE_AFTER_MSG);
                wire::put_i64(&mut b, after_id);
                b.extend_from_slice(&req.body);
                b
            }
            None => req.body.clone(),
        };
        if req.opts.gzip
            && req.opts.content_related
            && body.len() > 512
            && let Some(packed) = wire::gzip_if_smaller(&body)
        {
            body = packed;
        }
        Some(body)
    }

    fn write_message(&mut self, out: &mut Vec<u8>, body: &[u8], content: bool, now: Now) -> i64 {
        let msg_id = self.ids.next(now.unix_nanos);
        let seq_no = self.seq.next(content);
        wire::put_i64(out, msg_id);
        wire::put_i32(out, seq_no);
        wire::put_i32(out, i32::try_from(body.len()).unwrap_or(i32::MAX));
        out.extend_from_slice(body);
        msg_id
    }

    fn new_session(&mut self, rng: &mut impl Entropy) {
        self.session_id = random_i64(rng);
        self.seq.reset();
    }

    fn correct_time(&mut self, server_msg_id: i64, now: Now, rng: &mut impl Entropy) {
        let old = self.ids.time_offset;
        if self.ids.correct(server_msg_id, now.unix_nanos) {
            // Ids would go backwards: a fresh session keeps them valid.
            self.new_session(rng);
            self.ids.reset();
            let all: Vec<ReqId> = self
                .reqs
                .iter()
                .filter(|(_, r)| r.sent.is_some())
                .map(|(id, _)| *id)
                .collect();
            self.requeue(all);
        }
        if self.ids.time_offset != old {
            self.events
                .push_back(Event::TimeOffsetChanged(self.ids.time_offset));
        }
    }

    fn note_ignored(&mut self) {
        self.ignored = self.ignored.saturating_add(1);
        if self.ignored >= MAX_CONSECUTIVE_IGNORED {
            self.ignored = 0;
            self.events
                .push_back(Event::Reconnect(ReconnectReason::TooManyInvalid));
        }
    }

    fn remember_in(&mut self, msg_id: i64) {
        if self.recent_in.len() >= RECENT_IN
            && let Some(old) = self.recent_in.pop_front()
        {
            self.recent_in_set.remove(&old);
        }
        self.recent_in.push_back(msg_id);
        self.recent_in_set.insert(msg_id);
    }

    fn ack(&mut self, msg_id: i64, now: Now) {
        if self.pending_ack.is_empty() {
            self.ack_since = Some(now.instant);
        }
        self.pending_ack.push(msg_id);
    }

    fn set_salts(&mut self, salts: Vec<FutureSalt>) {
        let before = self.salt();
        self.salts = salts;
        if self.salt() != before {
            self.events.push_back(Event::SaltChanged(self.salt()));
        }
    }

    fn rotate_salts(&mut self, now: Now) {
        let server_now = self.ids.server_secs(now.unix_nanos);
        let before = self.salt();
        while let [.., next, _] = self.salts.as_slice() {
            if server_now < i64::from(next.valid_since).saturating_add(SALT_USE_DELAY) {
                break;
            }
            self.salts.pop();
        }
        if self.salt() != before {
            self.events.push_back(Event::SaltChanged(self.salt()));
        }
    }

    /// Completes a request, emitting a response for live user requests.
    fn finish(&mut self, id: ReqId, result: Result<Vec<u8>, InvocationError>) {
        let Some(req) = self.reqs.remove(&id) else {
            return;
        };
        if self.gate == Some(id) {
            self.gate = None;
        }
        if let Some(sent) = req.sent {
            self.by_msg_id.remove(&sent.msg_id);
        }
        match req.kind {
            Kind::User if !req.cancelled => {
                self.events.push_back(Event::Response { id, result });
            }
            Kind::Ping { .. } if self.ping == Some(id) => self.ping = None,
            Kind::FutureSalts if self.salts_in_flight == Some(id) => self.salts_in_flight = None,
            _ => {}
        }
    }

    /// Requests sent as `msg_id`, or inside the container `msg_id`. Untracked messages from that
    /// packet are queued again.
    fn pop_states(&mut self, msg_id: i64) -> Vec<ReqId> {
        if let Some(id) = self.by_msg_id.get(&msg_id) {
            return vec![*id];
        }
        let ids: Vec<ReqId> = self
            .reqs
            .iter()
            .filter(|(_, r)| r.sent.is_some_and(|s| s.container_id == msg_id))
            .map(|(id, _)| *id)
            .collect();
        let resend: Vec<Vec<u8>> = self
            .recent_untracked
            .iter()
            .filter(|u| u.msg_id == msg_id || u.container_id == msg_id)
            .map(|u| u.body.clone())
            .collect();
        self.recent_untracked
            .retain(|u| u.msg_id != msg_id && u.container_id != msg_id);
        self.raw_out.extend(resend);
        ids
    }

    /// Puts requests back at the front of the queue, oldest first, with new ids on next pack.
    fn requeue(&mut self, mut ids: Vec<ReqId>) {
        ids.sort_unstable();
        for id in ids.into_iter().rev() {
            let Some(req) = self.reqs.get_mut(&id) else {
                continue;
            };
            if let Some(sent) = req.sent.take() {
                self.by_msg_id.remove(&sent.msg_id);
            }
            if req.cancelled {
                self.reqs.remove(&id);
                continue;
            }
            if !self.queue.contains(&id) {
                self.queue.push_front(id);
            }
        }
    }

    fn handle(
        &mut self,
        msg_id: i64,
        seq_no: i32,
        body: &[u8],
        now: Now,
        rng: &mut impl Entropy,
        depth: u8,
    ) {
        if seq_no & 1 == 1 {
            self.ack(msg_id, now);
        }
        if let Err(e) = self.dispatch(msg_id, body, now, rng, depth) {
            tracing::warn!(error = %e, msg_id, "ignoring malformed service message");
        }
    }

    #[allow(clippy::too_many_lines)]
    fn dispatch(
        &mut self,
        msg_id: i64,
        body: &[u8],
        now: Now,
        rng: &mut impl Entropy,
        depth: u8,
    ) -> Result<(), WireError> {
        let mut r = Reader::new(body, "message");
        let ctor = r.u32()?;
        match ctor {
            wire::MSG_CONTAINER => {
                if depth >= MAX_DEPTH {
                    return Err(WireError {
                        what: "nested msg_container",
                    });
                }
                for m in wire::parse_container(r.rest())? {
                    if m.msg_id & 1 == 0 || self.recent_in_set.contains(&m.msg_id) {
                        if m.seq_no & 1 == 1 {
                            self.ack(m.msg_id, now);
                        }
                        continue;
                    }
                    self.remember_in(m.msg_id);
                    self.handle(
                        m.msg_id,
                        m.seq_no,
                        m.body,
                        now,
                        rng,
                        depth.saturating_add(1),
                    );
                }
            }
            wire::GZIP_PACKED => {
                if depth >= MAX_DEPTH {
                    return Err(WireError {
                        what: "nested gzip_packed",
                    });
                }
                let data = wire::gunzip(r.tl_bytes()?, self.cfg.max_gzip)?;
                self.dispatch(msg_id, &data, now, rng, depth.saturating_add(1))?;
            }
            wire::RPC_RESULT => {
                let req_msg_id = r.i64()?;
                let result = self.read_result(r.rest());
                if let Some(id) = self.by_msg_id.get(&req_msg_id).copied() {
                    let result = result.map_err(|e| self.with_cause(id, e));
                    self.finish(id, result);
                } else if let Err(InvocationError::Rpc { code, message, .. }) = result {
                    tracing::info!(code, %message, req_msg_id, "rpc error for unknown request");
                } else {
                    tracing::debug!(req_msg_id, "rpc result for unknown request");
                }
            }
            wire::PONG => {
                let ping_msg_id = r.i64()?;
                let _ping_id = r.i64()?;
                if let Some(id) = self.by_msg_id.get(&ping_msg_id).copied() {
                    self.finish(id, Ok(body.to_vec()));
                }
            }
            wire::BAD_SERVER_SALT => {
                let bad_msg_id = r.i64()?;
                let _seq = r.i32()?;
                let _code = r.i32()?;
                let salt = r.i64()?;
                self.set_salts(vec![FutureSalt {
                    valid_since: 0,
                    valid_until: i32::MAX,
                    salt,
                }]);
                let ids = self.pop_states(bad_msg_id);
                if let Some(f) = self.salts_in_flight
                    && ids.contains(&f)
                {
                    self.finish(f, Ok(Vec::new()));
                }
                self.requeue(ids);
            }
            wire::BAD_MSG_NOTIFICATION => {
                let bad_msg_id = r.i64()?;
                let _seq = r.i32()?;
                let code = r.i32()?;
                self.on_bad_msg(msg_id, bad_msg_id, code, now, rng);
            }
            wire::NEW_SESSION_CREATED => {
                let first_msg_id = r.i64()?;
                let _unique_id = r.i64()?;
                let salt = r.i64()?;
                self.set_salts(vec![FutureSalt {
                    valid_since: 0,
                    valid_until: i32::MAX,
                    salt,
                }]);
                self.events.push_back(Event::NewSession { first_msg_id });
            }
            wire::MSGS_ACK => {
                for id in r.long_vector(MAX_IDS)? {
                    // auth.logOut may never get an answer once acknowledged.
                    let Some(req) = self.by_msg_id.get(&id).copied() else {
                        continue;
                    };
                    let is_logout = self
                        .reqs
                        .get(&req)
                        .is_some_and(|q| wire::peek_u32(&q.body) == Some(wire::AUTH_LOG_OUT));
                    if is_logout {
                        let mut ok = Vec::with_capacity(8);
                        wire::put_u32(&mut ok, wire::AUTH_LOGGED_OUT);
                        wire::put_i32(&mut ok, 0);
                        self.finish(req, Ok(ok));
                    }
                }
            }
            wire::FUTURE_SALTS => {
                let req_msg_id = r.i64()?;
                let _now = r.i32()?;
                let n = usize::try_from(r.i32()?).map_err(|_| WireError {
                    what: "future_salts",
                })?;
                if n > 64 {
                    return Err(WireError {
                        what: "future_salts",
                    });
                }
                let mut salts = Vec::with_capacity(n);
                for _ in 0..n {
                    let valid_since = r.i32()?;
                    let valid_until = r.i32()?;
                    let salt = r.i64()?;
                    salts.push(FutureSalt {
                        valid_since,
                        valid_until,
                        salt,
                    });
                }
                let Some(id) = self.by_msg_id.get(&req_msg_id).copied() else {
                    return Ok(());
                };
                if self
                    .reqs
                    .get(&id)
                    .is_some_and(|q| q.kind == Kind::FutureSalts)
                {
                    if !salts.is_empty() {
                        salts.sort_by_key(|s| std::cmp::Reverse(s.valid_since));
                        self.set_salts(salts);
                        self.rotate_salts(now);
                    }
                    self.finish(id, Ok(Vec::new()));
                } else {
                    self.finish(id, Ok(body.to_vec()));
                }
            }
            wire::MSGS_STATE_REQ | wire::MSG_RESEND_REQ => {
                let ids = r.long_vector(MAX_IDS)?;
                let info: Vec<u8> = ids
                    .iter()
                    .map(|id| {
                        if self.recent_in_set.contains(id) {
                            4
                        } else {
                            1
                        }
                    })
                    .collect();
                let mut reply = Vec::with_capacity(info.len().saturating_add(16));
                wire::put_u32(&mut reply, wire::MSGS_STATE_INFO);
                wire::put_i64(&mut reply, msg_id);
                wire::put_tl_bytes(&mut reply, &info);
                self.raw_out.push_back(reply);
            }
            wire::MSG_DETAILED_INFO => {
                let our_msg_id = r.i64()?;
                let answer = r.i64()?;
                self.on_detailed_info(Some(our_msg_id), answer, now);
            }
            wire::MSG_NEW_DETAILED_INFO => {
                let answer = r.i64()?;
                self.on_detailed_info(None, answer, now);
            }
            wire::MSGS_STATE_INFO => {
                let req_msg_id = r.i64()?;
                if let Some(id) = self.by_msg_id.get(&req_msg_id).copied() {
                    self.finish(id, Ok(body.to_vec()));
                }
            }
            wire::DESTROY_SESSION_OK | wire::DESTROY_SESSION_NONE => {
                let session = r.i64()?.to_le_bytes();
                let id = self.reqs.iter().find_map(|(id, q)| {
                    let matches = q.sent.is_some()
                        && wire::peek_u32(&q.body) == Some(wire::DESTROY_SESSION)
                        && q.body.get(4..12) == Some(&session[..]);
                    matches.then_some(*id)
                });
                if let Some(id) = id {
                    self.finish(id, Ok(body.to_vec()));
                }
            }
            wire::DESTROY_AUTH_KEY_OK
            | wire::DESTROY_AUTH_KEY_NONE
            | wire::DESTROY_AUTH_KEY_FAIL => {
                let ids: Vec<ReqId> = self
                    .reqs
                    .iter()
                    .filter(|(_, q)| wire::peek_u32(&q.body) == Some(wire::DESTROY_AUTH_KEY))
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    self.finish(id, Ok(body.to_vec()));
                }
                if ctor == wire::DESTROY_AUTH_KEY_OK {
                    self.events.push_back(Event::AuthKeyDestroyed);
                }
            }
            wire::MSGS_ALL_INFO
            | wire::HTTP_WAIT
            | wire::MSG_COPY
            | wire::RPC_ANSWER_UNKNOWN
            | wire::RPC_ANSWER_DROPPED_RUNNING
            | wire::RPC_ANSWER_DROPPED => {
                tracing::debug!(ctor, "ignoring service message");
            }
            c if wire::UPDATES_FAMILY.contains(&c) => {
                self.events.push_back(Event::Updates(body.to_vec()));
            }
            c => tracing::warn!(ctor = c, "unexpected message from server"),
        }
        Ok(())
    }

    fn read_result(&self, data: &[u8]) -> Result<Vec<u8>, InvocationError> {
        let mut r = Reader::new(data, "rpc_result");
        match wire::peek_u32(data) {
            Some(wire::RPC_ERROR) => {
                let _ = r.u32();
                let code = r.i32().map_err(InvocationError::Malformed)?;
                let message = r.tl_bytes().map_err(InvocationError::Malformed)?;
                Err(InvocationError::Rpc {
                    code,
                    message: String::from_utf8_lossy(message).into_owned(),
                    caused_by: None,
                })
            }
            Some(wire::GZIP_PACKED) => {
                let _ = r.u32();
                let packed = r.tl_bytes().map_err(InvocationError::Malformed)?;
                wire::gunzip(packed, self.cfg.max_gzip).map_err(InvocationError::Malformed)
            }
            _ => Ok(data.to_vec()),
        }
    }

    fn with_cause(&self, id: ReqId, e: InvocationError) -> InvocationError {
        match e {
            InvocationError::Rpc { code, message, .. } => InvocationError::Rpc {
                code,
                message,
                caused_by: self.reqs.get(&id).and_then(|q| wire::peek_u32(&q.body)),
            },
            other => other,
        }
    }

    fn on_bad_msg(
        &mut self,
        msg_id: i64,
        bad_msg_id: i64,
        code: i32,
        now: Now,
        rng: &mut impl Entropy,
    ) {
        let ids = self.pop_states(bad_msg_id);
        match code {
            16 | 17 => {
                self.correct_time(msg_id, now, rng);
                self.requeue(ids);
            }
            32 | 33 => {
                // The server dropped our sequence context: start over with everything in flight.
                tracing::info!(code, "bad seqno, starting a new session");
                self.new_session(rng);
                let all: Vec<ReqId> = self
                    .reqs
                    .iter()
                    .filter(|(_, r)| r.sent.is_some())
                    .map(|(id, _)| *id)
                    .collect();
                self.requeue(all);
            }
            20 => {
                let mut retry = Vec::new();
                for id in ids {
                    match self.reqs.get_mut(&id) {
                        Some(req) if !req.retried_too_old => {
                            req.retried_too_old = true;
                            retry.push(id);
                        }
                        _ => self.finish(id, Err(InvocationError::BadMessage { code })),
                    }
                }
                self.requeue(retry);
            }
            _ => {
                for id in ids {
                    self.finish(id, Err(InvocationError::BadMessage { code }));
                }
            }
        }
    }

    fn on_detailed_info(&mut self, our_msg_id: Option<i64>, answer: i64, now: Now) {
        let received = self.recent_in_set.contains(&answer);
        let waiting = our_msg_id.is_some_and(|id| self.by_msg_id.contains_key(&id));
        if received || (our_msg_id.is_some() && !waiting) {
            self.ack(answer, now);
        } else {
            self.raw_out
                .push_back(wire::long_vector_message(wire::MSG_RESEND_REQ, &[answer]));
        }
    }
}

fn later(t: Instant, d: std::time::Duration) -> Instant {
    t.checked_add(d).unwrap_or(t)
}

fn random_i64(rng: &mut impl Entropy) -> i64 {
    let mut b = [0u8; 8];
    rng.fill(&mut b);
    i64::from_le_bytes(b)
}
