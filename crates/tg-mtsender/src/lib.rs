//! Tokio driver for one MTProto connection.
//!
//! [`spawn`] starts a task that owns a [`Session`] and a transport. Callers talk to it through a
//! cheap, cloneable [`Sender`]. The task connects (and reconnects) through a [`Connect`]
//! implementation, so the transport stack (TCP, proxies, obfuscation) lives elsewhere and tests
//! can plug in an in-memory one.
//!
//! Reads and writes run in their own small tasks, connected to the driver by channels. That keeps
//! the main loop's `select!` cancel-safe regardless of the transport, and a slow write never
//! stops incoming packets from being processed.

pub mod auth;

use std::collections::HashMap;
use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tg_mtproto::session::{
    EnqueueOpts, Entropy, Event, InvocationError, Now, ReqId, Session, TransportStatus,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// A frame received from the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// An encrypted packet.
    Packet(Vec<u8>),
    /// A 4-byte transport status code such as -404.
    Status(i32),
}

/// Receiving half of a connection. `recv` is only ever awaited to completion.
pub trait FrameRead: Send + 'static {
    /// Next frame. Errors end the connection.
    fn recv(&mut self) -> impl Future<Output = io::Result<Frame>> + Send;
}

/// Sending half of a connection.
pub trait FrameWrite: Send + 'static {
    /// Frames and writes one packet.
    fn send(&mut self, packet: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
}

/// Opens connections to one DC.
pub trait Connect: Send + Sync + 'static {
    /// Reading half.
    type Read: FrameRead;
    /// Writing half.
    type Write: FrameWrite;
    /// Opens a new connection.
    fn connect(&self) -> impl Future<Output = io::Result<(Self::Read, Self::Write)>> + Send;
}

/// Driver settings.
#[derive(Debug, Clone)]
pub struct Config {
    /// Connection attempts per (re)connect cycle; `None` retries forever.
    pub connection_retries: Option<u32>,
    /// First delay between attempts; doubles up to `max_retry_delay`, with ±20 % jitter.
    pub retry_delay: Duration,
    /// Upper bound of the retry delay.
    pub max_retry_delay: Duration,
    /// Timeout of one connection attempt.
    pub connect_timeout: Duration,
    /// Reconnect after the connection drops.
    pub auto_reconnect: bool,
    /// Capacity of the incoming-updates channel.
    pub updates_capacity: usize,
    /// Capacity of the command channel.
    pub commands_capacity: usize,
    /// Request sent first on every connection, before anything else
    /// (`invokeWithLayer(initConnection(...))`). Its answer arrives as [`Incoming::Initialized`].
    pub init_request: Option<Vec<u8>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connection_retries: Some(5),
            retry_delay: Duration::from_secs(1),
            max_retry_delay: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            auto_reconnect: true,
            updates_capacity: 1024,
            commands_capacity: 1024,
            init_request: None,
        }
    }
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InvokeError {
    /// Failure reported by the session (RPC error, bad message, too big, malformed).
    #[error(transparent)]
    Invocation(#[from] InvocationError),
    /// The connection is closed and will not come back.
    #[error("connection closed: {0}")]
    Closed(Closed),
}

/// Why the connection closed for good.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Closed {
    /// [`Sender::disconnect`] was called or every handle was dropped.
    #[error("disconnected")]
    Disconnected,
    /// The server does not know our auth key (-404). It must be discarded.
    #[error("auth key not found")]
    AuthKeyNotFound,
    /// The server rejected the DC id (-444).
    #[error("invalid dc")]
    InvalidDc,
    /// Reconnecting failed after every attempt.
    #[error("could not connect: {0}")]
    ConnectFailed(String),
}

/// Connection state, observable through [`Sender::state`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnState {
    /// Connecting for the first time or after a drop.
    Connecting {
        /// Attempt number, starting at 1.
        attempt: u32,
    },
    /// Connected; requests flow.
    Ready,
    /// Closed for good.
    Closed(Closed),
}

/// Things the layers above care about besides responses.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Incoming {
    /// An `Updates` object pushed by the server.
    Updates(Vec<u8>),
    /// Updates were dropped because the consumer fell behind; fetch the difference.
    UpdatesLost,
    /// The server started a new session; updates may have been missed.
    NewSession,
    /// The connection came back after a drop; fetch the difference.
    Reconnected,
    /// The salt in use changed.
    SaltChanged(i64),
    /// The clock offset changed.
    TimeOffsetChanged(i32),
    /// Answer to [`Config::init_request`] on a new connection.
    Initialized(Result<Vec<u8>, InvocationError>),
}

enum Cmd {
    Invoke {
        body: Vec<u8>,
        opts: EnqueueOpts,
        reply: oneshot::Sender<Result<Vec<u8>, InvokeError>>,
    },
    Disconnect {
        done: oneshot::Sender<()>,
    },
}

/// Handle to a running driver. Cheap to clone; dropping every clone shuts the driver down.
#[derive(Debug, Clone)]
pub struct Sender {
    tx: mpsc::Sender<Cmd>,
    state: watch::Receiver<ConnState>,
}

impl std::fmt::Debug for Cmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invoke { body, .. } => write!(f, "Invoke({} bytes)", body.len()),
            Self::Disconnect { .. } => f.write_str("Disconnect"),
        }
    }
}

impl Sender {
    /// Sends a serialized request and waits for its raw result.
    ///
    /// Dropping the future cancels the request; if it was already sent, its answer is
    /// discarded.
    ///
    /// # Errors
    /// See [`InvokeError`].
    pub async fn invoke(&self, body: Vec<u8>, opts: EnqueueOpts) -> Result<Vec<u8>, InvokeError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Invoke { body, opts, reply })
            .await
            .map_err(|_| self.closed())?;
        rx.await.map_err(|_| self.closed())?
    }

    fn closed(&self) -> InvokeError {
        match &*self.state.borrow() {
            ConnState::Closed(c) => InvokeError::Closed(c.clone()),
            _ => InvokeError::Closed(Closed::Disconnected),
        }
    }

    /// Current connection state.
    #[must_use]
    pub fn state(&self) -> ConnState {
        self.state.borrow().clone()
    }

    /// Whether requests are flowing right now.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        matches!(*self.state.borrow(), ConnState::Ready)
    }

    /// Waits until the state satisfies `f`, returning it.
    ///
    /// # Errors
    /// If the driver is gone.
    pub async fn wait_for(&self, f: impl Fn(&ConnState) -> bool) -> Result<ConnState, Closed> {
        let mut rx = self.state.clone();
        let state = rx
            .wait_for(|s| f(s))
            .await
            .map_err(|_| Closed::Disconnected)?;
        Ok(state.clone())
    }

    /// Fails pending requests, closes the connection and waits for the driver to stop.
    pub async fn disconnect(&self) {
        let (done, rx) = oneshot::channel();
        if self.tx.send(Cmd::Disconnect { done }).await.is_ok() {
            let _ = rx.await;
        }
    }
}

/// Starts a driver for `session` over connections made by `connector`.
///
/// Returns the handle, the stream of [`Incoming`] events and the task.
pub fn spawn<C: Connect>(
    connector: C,
    session: Session,
    cfg: Config,
) -> (Sender, mpsc::Receiver<Incoming>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(cfg.commands_capacity.max(1));
    let (incoming_tx, incoming_rx) = mpsc::channel(cfg.updates_capacity.max(1));
    let (state_tx, state_rx) = watch::channel(ConnState::Connecting { attempt: 1 });
    let driver = Driver {
        connector,
        session,
        cfg,
        cmds: rx,
        incoming: incoming_tx,
        updates_lost: false,
        state: state_tx,
        replies: HashMap::new(),
        rng: OsEntropy,
        shutdown: None,
        init_id: None,
    };
    let task = tokio::spawn(driver.run());
    (
        Sender {
            tx,
            state: state_rx,
        },
        incoming_rx,
        task,
    )
}

struct OsEntropy;

impl Entropy for OsEntropy {
    fn fill(&mut self, buf: &mut [u8]) {
        if let Err(e) = getrandom::fill(buf) {
            // Without an OS RNG nothing about MTProto is safe; there is no sane fallback.
            tracing::error!(error = %e, "OS random number generator failed");
            std::process::abort();
        }
    }
}

fn now() -> Now {
    let unix_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    Now {
        instant: tokio::time::Instant::now().into_std(),
        unix_nanos,
    }
}

type Reply = oneshot::Sender<Result<Vec<u8>, InvokeError>>;

struct Connection {
    frames: mpsc::Receiver<io::Result<Frame>>,
    packets: mpsc::Sender<Vec<u8>>,
    write_failed: oneshot::Receiver<io::Error>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

enum Outcome {
    Lost(String),
    Fatal(Closed),
    Shutdown,
}

struct Driver<C> {
    connector: C,
    session: Session,
    cfg: Config,
    cmds: mpsc::Receiver<Cmd>,
    incoming: mpsc::Sender<Incoming>,
    updates_lost: bool,
    state: watch::Sender<ConnState>,
    replies: HashMap<ReqId, Reply>,
    rng: OsEntropy,
    shutdown: Option<oneshot::Sender<()>>,
    init_id: Option<ReqId>,
}

impl<C: Connect> Driver<C> {
    async fn run(mut self) {
        let mut first = true;
        let closed = loop {
            let conn = match self.connect().await {
                Ok(c) => c,
                Err(outcome) => break outcome,
            };
            if let Some(init) = &self.cfg.init_request {
                self.init_id = Some(
                    self.session
                        .enqueue_gate(init.clone(), EnqueueOpts::default()),
                );
            }
            self.state.send_replace(ConnState::Ready);
            if !first {
                self.emit(Incoming::Reconnected);
            }
            first = false;
            match self.serve(conn).await {
                Outcome::Lost(why) => {
                    tracing::info!(%why, "connection lost");
                    self.session.on_connection_lost(&mut self.rng);
                    if !self.cfg.auto_reconnect {
                        break Closed::ConnectFailed(why);
                    }
                }
                Outcome::Fatal(c) => break c,
                Outcome::Shutdown => break Closed::Disconnected,
            }
        };
        self.close(closed);
    }

    fn close(&mut self, why: Closed) {
        self.session.shutdown();
        while self.session.poll_event().is_some() {}
        for (_, reply) in self.replies.drain() {
            let _ = reply.send(Err(InvokeError::Closed(why.clone())));
        }
        self.cmds.close();
        while let Ok(cmd) = self.cmds.try_recv() {
            match cmd {
                Cmd::Invoke { reply, .. } => {
                    let _ = reply.send(Err(InvokeError::Closed(why.clone())));
                }
                Cmd::Disconnect { done } => {
                    let _ = done.send(());
                }
            }
        }
        self.state.send_replace(ConnState::Closed(why));
        if let Some(done) = self.shutdown.take() {
            let _ = done.send(());
        }
    }

    /// Connects with retries. Commands keep being queued meanwhile.
    async fn connect(&mut self) -> Result<Connection, Closed> {
        let mut attempt: u32 = 0;
        let mut delay = self.cfg.retry_delay;
        loop {
            attempt = attempt.saturating_add(1);
            self.state.send_replace(ConnState::Connecting { attempt });
            let res =
                tokio::time::timeout(self.cfg.connect_timeout, self.connector.connect()).await;
            let err = match res {
                Ok(Ok((r, w))) => return Ok(start_io(r, w)),
                Ok(Err(e)) => e.to_string(),
                Err(_) => "connect timed out".to_owned(),
            };
            tracing::warn!(attempt, error = %err, "connection attempt failed");
            if self
                .cfg
                .connection_retries
                .is_some_and(|n| attempt >= n.max(1))
            {
                return Err(Closed::ConnectFailed(err));
            }
            let sleep = tokio::time::sleep(jitter(delay, &mut self.rng));
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    cmd = self.cmds.recv() => match cmd {
                        Some(cmd) => {
                            if self.on_cmd(cmd) {
                                return Err(Closed::Disconnected);
                            }
                        }
                        None => return Err(Closed::Disconnected),
                    },
                }
            }
            delay = delay.saturating_mul(2).min(self.cfg.max_retry_delay);
        }
    }

    /// Runs one connection until it drops. Returns why.
    async fn serve(&mut self, mut conn: Connection) -> Outcome {
        loop {
            if let Some(outcome) = self.pump(&conn).await {
                return outcome;
            }
            let deadline = self
                .session
                .next_deadline()
                .map(tokio::time::Instant::from_std);
            let tick = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                cmd = self.cmds.recv() => match cmd {
                    Some(cmd) => {
                        if self.on_cmd(cmd) {
                            return Outcome::Shutdown;
                        }
                    }
                    None => return Outcome::Shutdown,
                },
                frame = conn.frames.recv() => match frame {
                    Some(Ok(Frame::Packet(mut p))) => {
                        self.session.on_packet(&mut p, now(), &mut self.rng);
                    }
                    Some(Ok(Frame::Status(code))) => self.session.on_transport_status(code),
                    Some(Err(e)) => return Outcome::Lost(e.to_string()),
                    None => return Outcome::Lost("reader stopped".to_owned()),
                },
                err = &mut conn.write_failed => {
                    let why = err.map_or_else(|_| "writer stopped".to_owned(), |e| e.to_string());
                    return Outcome::Lost(why);
                }
                () = tick => self.session.on_tick(now(), &mut self.rng),
            }
        }
    }

    /// Handles a command; returns true on disconnect.
    fn on_cmd(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Invoke { body, opts, reply } => {
                let id = self.session.enqueue(body, opts);
                self.replies.insert(id, reply);
                false
            }
            Cmd::Disconnect { done } => {
                self.shutdown = Some(done);
                true
            }
        }
    }

    /// Delivers events and writes whatever the session wants to send.
    async fn pump(&mut self, conn: &Connection) -> Option<Outcome> {
        let cancelled: Vec<ReqId> = self
            .replies
            .iter()
            .filter(|(_, r)| r.is_closed())
            .map(|(id, _)| *id)
            .collect();
        for id in cancelled {
            self.replies.remove(&id);
            self.session.cancel(id);
        }
        while let Some(packet) = self.session.poll_transmit(now(), &mut self.rng) {
            if conn.packets.send(packet).await.is_err() {
                return Some(Outcome::Lost("writer stopped".to_owned()));
            }
        }
        while let Some(event) = self.session.poll_event() {
            if let Some(outcome) = self.on_event(event) {
                return Some(outcome);
            }
        }
        None
    }

    fn on_event(&mut self, event: Event) -> Option<Outcome> {
        match event {
            Event::Response { id, result } if self.init_id == Some(id) => {
                self.init_id = None;
                // Delivered even when the consumer is behind: the client waits for it.
                let _ = self.incoming.try_send(Incoming::Initialized(result));
            }
            Event::Response { id, result } => {
                if let Some(reply) = self.replies.remove(&id) {
                    let _ = reply.send(result.map_err(InvokeError::from));
                }
            }
            Event::Updates(u) => self.emit(Incoming::Updates(u)),
            Event::NewSession { .. } => self.emit(Incoming::NewSession),
            Event::SaltChanged(s) => self.emit(Incoming::SaltChanged(s)),
            Event::TimeOffsetChanged(t) => self.emit(Incoming::TimeOffsetChanged(t)),
            Event::Transport(TransportStatus::AuthKeyNotFound) | Event::AuthKeyDestroyed => {
                return Some(Outcome::Fatal(Closed::AuthKeyNotFound));
            }
            Event::Transport(TransportStatus::InvalidDc) => {
                return Some(Outcome::Fatal(Closed::InvalidDc));
            }
            Event::Transport(status) => {
                return Some(Outcome::Lost(format!("transport error {status:?}")));
            }
            Event::Reconnect(reason) => return Some(Outcome::Lost(format!("{reason:?}"))),
            _ => {}
        }
        None
    }

    /// Sends to the incoming channel without blocking. When the consumer falls behind, updates
    /// are dropped and an [`Incoming::UpdatesLost`] marker is delivered once there is room.
    fn emit(&mut self, item: Incoming) {
        if self.updates_lost {
            if self.incoming.try_send(Incoming::UpdatesLost).is_err() {
                return;
            }
            self.updates_lost = false;
        }
        if let Err(mpsc::error::TrySendError::Full(item)) = self.incoming.try_send(item)
            && matches!(
                item,
                Incoming::Updates(_) | Incoming::NewSession | Incoming::Reconnected
            )
        {
            self.updates_lost = true;
        }
    }
}

fn start_io<R: FrameRead, W: FrameWrite>(mut r: R, mut w: W) -> Connection {
    let (frames_tx, frames) = mpsc::channel(64);
    let (packets, mut packets_rx) = mpsc::channel::<Vec<u8>>(8);
    let (fail_tx, write_failed) = oneshot::channel();
    let reader = tokio::spawn(async move {
        loop {
            let frame = r.recv().await;
            let stop = frame.is_err();
            if frames_tx.send(frame).await.is_err() || stop {
                break;
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(p) = packets_rx.recv().await {
            if let Err(e) = w.send(&p).await {
                let _ = fail_tx.send(e);
                return;
            }
        }
    });
    Connection {
        frames,
        packets,
        write_failed,
        reader,
        writer,
    }
}

fn jitter(d: Duration, rng: &mut impl Entropy) -> Duration {
    let mut b = [0u8; 1];
    rng.fill(&mut b);
    // 0.8 ..= 1.2 of the delay.
    let pct = 80u32.saturating_add(u32::from(b[0]) % 41);
    d.saturating_mul(pct) / 100
}

#[cfg(test)]
mod tests;
