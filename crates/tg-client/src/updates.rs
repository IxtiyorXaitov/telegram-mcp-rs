//! Drives the update message box: feeds it what the server pushes, fetches differences when it
//! asks for them and hands out ordered batches.

use std::future::Future;

use tg_mtsender::Incoming;
use tg_updates::{Batch, ChannelDiffEnd, Entry, MessageBox, UpdateState, adapt};
use tl_api::runtime::Deserializable;
use tl_api::{enums, functions};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::client::{Client, Network, Store};
use crate::error::Error;

/// Requests the runner needs. Implemented for [`Client`]; tests use a scripted fake.
pub trait DiffSource: Send + Sync + 'static {
    /// `updates.getState`.
    fn get_state(&self) -> impl Future<Output = Result<enums::updates::State, Error>> + Send;
    /// `updates.getDifference`.
    fn get_difference(
        &self,
        req: functions::updates::GetDifference,
    ) -> impl Future<Output = Result<enums::updates::Difference, Error>> + Send;
    /// `updates.getChannelDifference`.
    fn get_channel_difference(
        &self,
        req: functions::updates::GetChannelDifference,
    ) -> impl Future<Output = Result<enums::updates::ChannelDifference, Error>> + Send;
}

impl<N: Network, S: Store> DiffSource for Client<N, S> {
    async fn get_state(&self) -> Result<enums::updates::State, Error> {
        self.invoke(&functions::updates::GetState).await
    }

    async fn get_difference(
        &self,
        req: functions::updates::GetDifference,
    ) -> Result<enums::updates::Difference, Error> {
        self.invoke(&req).await
    }

    async fn get_channel_difference(
        &self,
        req: functions::updates::GetChannelDifference,
    ) -> Result<enums::updates::ChannelDifference, Error> {
        self.invoke(&req).await
    }
}

/// Where the runner keeps its state and learns channel access hashes.
pub trait UpdateHost: Send + Sync + 'static {
    /// Saved state, if any.
    fn load_state(&self) -> Option<(UpdateState, Vec<(i64, i32)>)>;
    /// Persists the state (called after every applied batch).
    fn save_state(
        &self,
        state: UpdateState,
        channels: Vec<(i64, i32)>,
    ) -> impl Future<Output = ()> + Send;
    /// Access hash of a channel, from the peer cache.
    fn channel_hash(&self, channel_id: i64) -> Option<i64>;
    /// Users and chats seen in a batch, for the peer cache.
    fn absorb(&self, users: &[enums::User], chats: &[enums::Chat]);
}

/// Runner settings.
#[derive(Debug, Clone, Copy)]
pub struct RunnerConfig {
    /// The logged-in account is a bot (bigger channel difference limit).
    pub bot: bool,
    /// Capacity of the output channel.
    pub capacity: usize,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            bot: false,
            capacity: 256,
        }
    }
}

/// Input for updates that came back as the answer to our own requests (they move pts but are
/// not dispatched).
#[derive(Debug, Clone)]
pub struct OwnUpdates(mpsc::Sender<enums::Updates>);

impl OwnUpdates {
    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn for_tests(tx: mpsc::Sender<enums::Updates>) -> Self {
        Self(tx)
    }

    /// Feeds an `Updates` answer. Never blocks; if the runner is far behind it is dropped and
    /// the gap is recovered with a difference.
    pub fn feed(&self, updates: enums::Updates) {
        if self.0.try_send(updates).is_err() {
            tracing::debug!("own updates dropped");
        }
    }
}

/// Starts the runner. Returns the ordered batches and the input for own updates; the runner
/// stops when `incoming` closes or the batch receiver is dropped.
pub fn spawn<D: DiffSource, H: UpdateHost>(
    source: D,
    host: H,
    incoming: mpsc::Receiver<Incoming>,
    cfg: RunnerConfig,
) -> (
    mpsc::Receiver<Batch>,
    OwnUpdates,
    tokio::task::JoinHandle<()>,
) {
    let (out, rx) = mpsc::channel(cfg.capacity.max(1));
    let (own_tx, own_rx) = mpsc::channel(cfg.capacity.max(1));
    let runner = Runner {
        source,
        host,
        mb: MessageBox::new(),
        cfg,
        out,
        incoming,
        own: own_rx,
    };
    let task = tokio::spawn(runner.run());
    (rx, OwnUpdates(own_tx), task)
}

struct Runner<D, H> {
    source: D,
    host: H,
    mb: MessageBox,
    cfg: RunnerConfig,
    out: mpsc::Sender<Batch>,
    incoming: mpsc::Receiver<Incoming>,
    own: mpsc::Receiver<enums::Updates>,
}

fn now() -> std::time::Instant {
    Instant::now().into_std()
}

/// Errors that mean we can no longer read a channel.
fn channel_gone(e: &Error) -> bool {
    matches!(
        e,
        Error::Rpc(r) if matches!(
            r.message.as_str(),
            "CHANNEL_PRIVATE" | "CHANNEL_INVALID" | "CHANNEL_PUBLIC_GROUP_NA" | "USER_BANNED_IN_CHANNEL"
        )
    )
}

impl<D: DiffSource, H: UpdateHost> Runner<D, H> {
    async fn run(mut self) {
        if !self.start().await {
            return;
        }
        loop {
            if !self.fetch_differences().await {
                return;
            }
            let deadline = Instant::from_std(self.mb.check_deadlines(now()));
            if self.mb.get_difference().is_some() {
                continue;
            }
            tokio::select! {
                ev = self.incoming.recv() => match ev {
                    Some(ev) => {
                        if !self.on_incoming(ev).await {
                            return;
                        }
                    }
                    None => return,
                },
                Some(own) = self.own.recv() => {
                    if !self.apply(own, true).await {
                        return;
                    }
                }
                () = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// Loads or fetches the initial state. Returns false when the output is gone.
    async fn start(&mut self) -> bool {
        if let Some((state, channels)) = self.host.load_state()
            && state.pts != 0
        {
            self.mb.load(state, &channels, now());
            // Catch up on what happened while we were away.
            self.mb.try_begin_get_diff(Entry::Account);
            return true;
        }
        match self.source.get_state().await {
            Ok(enums::updates::State::State(s)) => {
                self.mb.set_state(&s, true, now());
                self.save().await;
            }
            Ok(_) => {}
            Err(e) if e.is_disconnected() => {
                tracing::debug!("update state not fetched: the client is shutting down");
            }
            Err(e) => tracing::warn!(error = %e, "could not fetch the update state"),
        }
        !self.out.is_closed()
    }

    async fn on_incoming(&mut self, ev: Incoming) -> bool {
        match ev {
            Incoming::Updates(bytes) => match enums::Updates::from_bytes(&bytes) {
                Ok(u) => return self.apply(u, false).await,
                Err(e) => tracing::warn!(error = %e, "could not decode updates"),
            },
            Incoming::UpdatesLost | Incoming::NewSession | Incoming::Reconnected => {
                if self.mb.is_empty() {
                    if let Ok(enums::updates::State::State(s)) = self.source.get_state().await {
                        self.mb.set_state(&s, true, now());
                    }
                } else {
                    self.mb.try_begin_get_diff(Entry::Account);
                }
            }
            _ => {}
        }
        true
    }

    async fn apply(&mut self, updates: enums::Updates, own: bool) -> bool {
        match self.mb.process_updates(adapt(updates, own), now()) {
            Ok(batch) => self.emit(batch).await,
            // The box marked the entry; the next loop fetches the difference.
            Err(_) => true,
        }
    }

    async fn emit(&mut self, batch: Batch) -> bool {
        self.host.absorb(&batch.users, &batch.chats);
        self.save().await;
        if batch.updates.is_empty() {
            return true;
        }
        self.out.send(batch).await.is_ok()
    }

    async fn save(&self) {
        let (state, channels) = self.mb.session_state();
        self.host.save_state(state, channels).await;
    }

    /// Fetches every pending difference. Returns false when the output is gone.
    async fn fetch_differences(&mut self) -> bool {
        while let Some(req) = self.mb.get_difference() {
            match self.source.get_difference(req).await {
                Ok(diff) => {
                    let batch = self.mb.apply_difference(diff, now());
                    if !self.emit(batch).await {
                        return false;
                    }
                }
                Err(e) => {
                    if e.is_disconnected() {
                        tracing::debug!("getDifference stopped: the client is shutting down");
                    } else {
                        tracing::warn!(error = %e, "getDifference failed");
                    }
                    self.mb.end_difference(now());
                    break;
                }
            }
        }
        let bot = self.cfg.bot;
        loop {
            let host = &self.host;
            let Some((id, req)) =
                self.mb
                    .get_channel_difference(|id| host.channel_hash(id), bot, now())
            else {
                break;
            };
            match self.source.get_channel_difference(req).await {
                Ok(diff) => {
                    let batch = self.mb.apply_channel_difference(id, diff, now());
                    if !self.emit(batch).await {
                        return false;
                    }
                }
                Err(e) => {
                    let why = if channel_gone(&e) {
                        ChannelDiffEnd::Banned
                    } else {
                        ChannelDiffEnd::TemporaryServerIssues
                    };
                    tracing::debug!(error = %e, channel = id, "getChannelDifference failed");
                    self.mb.end_channel_difference(id, why, now());
                }
            }
        }
        true
    }
}

#[cfg(test)]
#[path = "updates_tests.rs"]
mod tests;
