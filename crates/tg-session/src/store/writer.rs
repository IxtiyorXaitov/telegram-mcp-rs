//! The single writer task of a persistent store.
//!
//! Every disk write of an account goes through this task. Writers elsewhere update memory,
//! mark the changed keys dirty, and then either wait for a durable commit (critical writes) or
//! just nudge the task (cache writes). At commit time the task takes the dirty keys, encodes
//! the current in-memory values and writes them in one transaction, so concurrent writers can
//! never land on disk out of order.
//!
//! Commit classes:
//! - durable: `Durability::Immediate` with two-phase commit; requested by critical writes,
//!   by `flush`, every `durable_interval` after a non-durable commit, and on shutdown;
//! - group: `Durability::None`, `group_delay` after the first dirty cache write or as soon as
//!   `group_max` cache records are dirty.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use redb::Database;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::crypto::Cipher;
use crate::error::StoreError;
use crate::store::Shared;
use crate::store::disk;

/// Messages to the writer task.
pub(crate) enum Op {
    /// Make everything written so far durable, then reply.
    Commit(oneshot::Sender<Result<(), StoreError>>),
    /// Cache records became dirty.
    Nudge,
    /// Final durable commit, then stop.
    Shutdown(oneshot::Sender<Result<(), StoreError>>),
    /// Stop at once without writing anything, as if the process had died.
    #[cfg(test)]
    Halt,
}

/// Commit timing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    pub(crate) group_delay: Duration,
    pub(crate) group_max: usize,
    pub(crate) durable_interval: Duration,
}

pub(crate) struct Writer {
    pub(crate) rx: mpsc::Receiver<Op>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) db: Arc<Database>,
    pub(crate) cipher: Arc<Cipher>,
    pub(crate) path: Arc<PathBuf>,
    pub(crate) timing: Timing,
    nondurable: bool,
    group_deadline: Option<Instant>,
    durable_deadline: Option<Instant>,
}

enum Wake {
    Op(Option<Op>),
    Group,
    Durable,
}

impl Writer {
    pub(crate) fn new(
        rx: mpsc::Receiver<Op>,
        shared: Arc<Shared>,
        db: Database,
        cipher: Cipher,
        path: PathBuf,
        timing: Timing,
    ) -> Self {
        Self {
            rx,
            shared,
            db: Arc::new(db),
            cipher: Arc::new(cipher),
            path: Arc::new(path),
            timing,
            nondurable: false,
            group_deadline: None,
            durable_deadline: None,
        }
    }

    pub(crate) async fn run(mut self) {
        loop {
            let group_at = self.group_deadline;
            let durable_at = self.durable_deadline;
            let wake = tokio::select! {
                op = self.rx.recv() => Wake::Op(op),
                () = sleep_until(group_at), if group_at.is_some() => Wake::Group,
                () = sleep_until(durable_at), if durable_at.is_some() => Wake::Durable,
            };
            match wake {
                Wake::Op(None) => {
                    // Every handle was dropped without a shutdown: still leave the file durable.
                    let _ = self.commit(true).await;
                    break;
                }
                Wake::Op(Some(Op::Commit(reply))) => {
                    let result = self.commit(true).await;
                    let _ = reply.send(result);
                }
                Wake::Op(Some(Op::Nudge)) => {
                    self.shared.nudged.store(false, Ordering::Release);
                }
                Wake::Op(Some(Op::Shutdown(reply))) => {
                    let result = self.commit(true).await;
                    let _ = reply.send(result);
                    break;
                }
                #[cfg(test)]
                Wake::Op(Some(Op::Halt)) => break,
                Wake::Group => {
                    self.group_deadline = None;
                    let _ = self.commit(false).await;
                }
                Wake::Durable => {
                    self.durable_deadline = None;
                    if self.nondurable {
                        let _ = self.commit(true).await;
                    }
                }
            }
            self.schedule().await;
        }
    }

    /// Arms the timers (or commits right away) based on what is still pending.
    async fn schedule(&mut self) {
        let cache_dirty = self.shared.state.read().dirty.keys.cache_len();
        if cache_dirty >= self.timing.group_max {
            self.group_deadline = None;
            let _ = self.commit(false).await;
        } else if cache_dirty > 0 && self.group_deadline.is_none() {
            self.group_deadline = Some(after(self.timing.group_delay));
        }
        if self.nondurable && self.durable_deadline.is_none() {
            self.durable_deadline = Some(after(self.timing.durable_interval));
        }
    }

    async fn commit(&mut self, durable: bool) -> Result<(), StoreError> {
        let taken = self.shared.state.write().take();
        if taken.puts.is_empty() && !(durable && self.nondurable) {
            return Ok(());
        }
        let db = Arc::clone(&self.db);
        let cipher = Arc::clone(&self.cipher);
        let path = Arc::clone(&self.path);
        let puts = taken.puts;
        let result = tokio::task::spawn_blocking(move || {
            disk::write_batch(&db, &path, &cipher, &puts, durable)
        })
        .await
        .map_err(|e| StoreError::Task(e.to_string()))
        .and_then(|r| r);
        match &result {
            Ok(()) if durable => {
                self.nondurable = false;
                self.durable_deadline = None;
            }
            Ok(()) => self.nondurable = true,
            Err(e) => {
                tracing::error!(error = %e, durable, "session store commit failed; will retry");
                self.shared.state.write().dirty.restore(taken.keys);
            }
        }
        result
    }
}

fn after(delay: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(delay).unwrap_or(now)
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
