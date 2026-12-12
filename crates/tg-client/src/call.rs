//! Retry policy around a single request: server errors, flood waits and remembered waits.
//!
//! The per-call flood threshold is honoured both for the pre-emptive check against remembered
//! waits and for sleeping on a fresh `FLOOD_WAIT`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tg_mtproto::session::EnqueueOpts;
use tg_mtsender::InvokeError;
use tokio::time::Instant;

use crate::error::{Error, RpcError};

/// Longest flood wait anyone may choose to sleep through.
pub const MAX_FLOOD_SLEEP: Duration = Duration::from_hours(24);

/// Remembered waits shorter than this are not worth honouring.
const FORGET_BELOW: Duration = Duration::from_secs(3);

/// Client-wide retry settings.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Retries after the first attempt; `None` retries forever.
    pub request_retries: Option<u32>,
    /// Pause before retrying an internal server error.
    pub server_error_delay: Duration,
    /// Flood waits up to this long are slept through automatically.
    pub flood_sleep_threshold: Duration,
    /// After the last attempt, return its error instead of [`Error::Unsuccessful`].
    pub raise_last_call_error: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            request_retries: Some(5),
            server_error_delay: Duration::from_secs(2),
            flood_sleep_threshold: Duration::from_secs(60),
            raise_last_call_error: false,
        }
    }
}

/// Per-call overrides.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallOpts {
    /// Overrides [`RetryPolicy::flood_sleep_threshold`] for this call (0 never sleeps).
    pub flood_sleep_threshold: Option<Duration>,
    /// Message-level options (gzip, ordering).
    pub enqueue: Option<EnqueueOpts>,
}

/// Flood waits per request constructor, shared by all calls of a client.
#[derive(Debug, Default)]
pub struct FloodCache {
    until: Mutex<HashMap<u32, Instant>>,
}

impl FloodCache {
    fn remaining(&self, ctor: u32) -> Option<Duration> {
        let mut map = self
            .until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let until = *map.get(&ctor)?;
        let left = until.saturating_duration_since(Instant::now());
        if left < FORGET_BELOW {
            map.remove(&ctor);
            return None;
        }
        Some(left)
    }

    fn forget(&self, ctor: u32) {
        self.until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&ctor);
    }

    fn remember(&self, ctor: u32, wait: Duration) {
        if let Some(t) = Instant::now().checked_add(wait) {
            self.until
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(ctor, t);
        }
    }
}

/// Something that can send one serialized request and wait for the raw answer.
pub trait RawInvoke: Send + Sync {
    /// Sends `body` and waits for its result.
    fn invoke_raw(
        &self,
        body: Vec<u8>,
        opts: EnqueueOpts,
    ) -> impl Future<Output = Result<Vec<u8>, InvokeError>> + Send;
}

impl RawInvoke for tg_mtsender::Sender {
    fn invoke_raw(
        &self,
        body: Vec<u8>,
        opts: EnqueueOpts,
    ) -> impl Future<Output = Result<Vec<u8>, InvokeError>> + Send {
        self.invoke(body, opts)
    }
}

fn flood_error(ctor: u32, wait: Duration) -> Error {
    let secs = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() >= 500_000_000));
    Error::Rpc(RpcError::new(420, format!("FLOOD_WAIT_{secs}"), Some(ctor)))
}

/// Sends `body` with retries. `ctor` is the request's constructor id (for the flood cache).
///
/// `*_MIGRATE_X` errors are returned to the caller, which decides whether to switch DCs.
///
/// # Errors
/// The last error, or [`Error::Unsuccessful`]; see [`RetryPolicy`].
pub async fn call_raw(
    inv: &impl RawInvoke,
    flood: &FloodCache,
    policy: &RetryPolicy,
    ctor: u32,
    body: Vec<u8>,
    opts: CallOpts,
) -> Result<Vec<u8>, Error> {
    let threshold = opts
        .flood_sleep_threshold
        .unwrap_or(policy.flood_sleep_threshold)
        .min(MAX_FLOOD_SLEEP);
    if let Some(left) = flood.remaining(ctor) {
        if left > threshold {
            return Err(flood_error(ctor, left));
        }
        tracing::info!(
            ctor,
            secs = left.as_secs(),
            "sleeping through a remembered flood wait"
        );
        tokio::time::sleep(left).await;
        flood.forget(ctor);
    }

    let enqueue = opts.enqueue.unwrap_or_default();
    let mut attempt: u32 = 0;
    let mut last: Option<Error> = None;
    loop {
        if policy.request_retries.is_some_and(|n| attempt > n) {
            break;
        }
        attempt = attempt.saturating_add(1);
        let err = match inv.invoke_raw(body.clone(), enqueue).await {
            Ok(result) => return Ok(result),
            Err(e) => Error::from(e),
        };
        let Error::Rpc(rpc) = &err else {
            return Err(err);
        };
        if rpc.is_server_error() {
            tracing::warn!(error = %rpc, attempt, "server error, retrying");
            last = Some(err);
            tokio::time::sleep(policy.server_error_delay).await;
            continue;
        }
        if let Some(secs) = rpc.flood_wait_secs() {
            let wait = Duration::from_secs(u64::from(secs.max(1)));
            if !rpc.is("SlowModeWaitError") {
                flood.remember(ctor, wait);
            }
            if wait > threshold {
                return Err(err);
            }
            tracing::info!(error = %rpc, "sleeping through flood wait");
            last = Some(err);
            tokio::time::sleep(wait).await;
            continue;
        }
        return Err(err);
    }
    match last {
        Some(e) if policy.raise_last_call_error => Err(e),
        _ => Err(Error::Unsuccessful { attempts: attempt }),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::unused_async_trait_impl
)]
mod tests {
    use std::sync::Mutex;

    use tg_mtproto::session::InvocationError;

    use super::*;

    struct Script {
        answers: Mutex<Vec<Result<Vec<u8>, InvokeError>>>,
        calls: Mutex<u32>,
    }

    impl Script {
        fn new(mut answers: Vec<Result<Vec<u8>, InvokeError>>) -> Self {
            answers.reverse();
            Self {
                answers: Mutex::new(answers),
                calls: Mutex::new(0),
            }
        }
        fn calls(&self) -> u32 {
            *self.calls.lock().unwrap()
        }
    }

    impl RawInvoke for Script {
        async fn invoke_raw(&self, _: Vec<u8>, _: EnqueueOpts) -> Result<Vec<u8>, InvokeError> {
            *self.calls.lock().unwrap() += 1;
            self.answers.lock().unwrap().pop().unwrap_or(Ok(vec![1]))
        }
    }

    fn rpc(code: i32, msg: &str) -> Result<Vec<u8>, InvokeError> {
        Err(InvokeError::Invocation(InvocationError::Rpc {
            code,
            message: msg.into(),
            caused_by: Some(7),
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn server_errors_are_retried() {
        let s = Script::new(vec![
            rpc(500, "INTERNAL"),
            rpc(-503, "Timeout"),
            Ok(vec![9]),
        ]);
        let start = Instant::now();
        let (flood, policy) = (FloodCache::default(), RetryPolicy::default());
        let r = call_raw(&s, &flood, &policy, 7, vec![], CallOpts::default());
        assert_eq!(r.await.unwrap(), vec![9]);
        assert_eq!(s.calls(), 3);
        assert_eq!(start.elapsed(), Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_retries() {
        let s = Script::new((0..10).map(|_| rpc(500, "X")).collect());
        let policy = RetryPolicy {
            request_retries: Some(2),
            ..RetryPolicy::default()
        };
        let r = call_raw(
            &s,
            &FloodCache::default(),
            &policy,
            7,
            vec![],
            CallOpts::default(),
        )
        .await;
        assert_eq!(r, Err(Error::Unsuccessful { attempts: 3 }));
        let policy = RetryPolicy {
            request_retries: Some(0),
            raise_last_call_error: true,
            ..policy
        };
        let r = call_raw(
            &s,
            &FloodCache::default(),
            &policy,
            7,
            vec![],
            CallOpts::default(),
        )
        .await;
        assert!(matches!(r, Err(Error::Rpc(e)) if e.code == 500));
    }

    #[tokio::test(start_paused = true)]
    async fn flood_waits_sleep_or_raise() {
        let flood = FloodCache::default();
        let s = Script::new(vec![
            rpc(420, "FLOOD_WAIT_0"),
            rpc(420, "FLOOD_WAIT_5"),
            Ok(vec![2]),
        ]);
        let start = Instant::now();
        let r = call_raw(
            &s,
            &flood,
            &RetryPolicy::default(),
            7,
            vec![],
            CallOpts::default(),
        )
        .await;
        assert_eq!(r.unwrap(), vec![2]);
        assert_eq!(start.elapsed(), Duration::from_secs(6));

        // Per-call threshold 0: raise immediately, and remember the wait.
        let s = Script::new(vec![rpc(420, "FLOOD_WAIT_30")]);
        let opts = CallOpts {
            flood_sleep_threshold: Some(Duration::ZERO),
            ..CallOpts::default()
        };
        let r = call_raw(&s, &flood, &RetryPolicy::default(), 8, vec![], opts).await;
        let e = r.unwrap_err();
        assert_eq!(e.rpc().unwrap().flood_wait_secs(), Some(30));

        // The next call with the same constructor is refused without being sent.
        let s = Script::new(vec![]);
        let r = call_raw(&s, &flood, &RetryPolicy::default(), 8, vec![], opts).await;
        assert_eq!(r.unwrap_err().rpc().unwrap().class_name, "FloodWaitError");
        assert_eq!(s.calls(), 0);

        // With a big enough threshold it sleeps the rest and then sends.
        let r = call_raw(
            &s,
            &flood,
            &RetryPolicy::default(),
            8,
            vec![],
            CallOpts::default(),
        )
        .await;
        assert_eq!(r.unwrap(), vec![1]);
        assert_eq!(s.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_mode_is_not_remembered() {
        let flood = FloodCache::default();
        let s = Script::new(vec![rpc(420, "SLOWMODE_WAIT_100")]);
        let r = call_raw(
            &s,
            &flood,
            &RetryPolicy::default(),
            9,
            vec![],
            CallOpts::default(),
        )
        .await;
        assert_eq!(
            r.unwrap_err().rpc().unwrap().class_name,
            "SlowModeWaitError"
        );
        assert!(flood.remaining(9).is_none());
    }

    #[tokio::test]
    async fn other_errors_are_returned() {
        let s = Script::new(vec![rpc(303, "USER_MIGRATE_4")]);
        let (flood, policy) = (FloodCache::default(), RetryPolicy::default());
        let r = call_raw(&s, &flood, &policy, 7, vec![], CallOpts::default());
        let e = r.await.unwrap_err();
        assert_eq!(e.rpc().unwrap().migrate_dc(), Some(4));
        assert_eq!(s.calls(), 1);
    }
}
