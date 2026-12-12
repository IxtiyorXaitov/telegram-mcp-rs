//! Creating an auth key over a fresh connection.

use std::io;
use std::time::Duration;

use tg_crypto::SafePrimeCache;
use tg_mtproto::handshake::{
    self, Finished, HandshakeError, Outcome, STEP2_RANDOM_LEN, STEP3_RANDOM_LEN, Step2Options,
};
use tg_mtproto::plain::{self, MsgIdGenerator, PlainError};

use tg_mtproto::session::Entropy;

use crate::{Frame, FrameRead, FrameWrite, OsEntropy};

/// Handshake settings.
#[derive(Debug, Clone, Copy)]
pub struct AuthKeyOpts {
    /// Value for the `dc` field of the inner data (see [`handshake::inner_data_dc_id`]).
    pub dc: Option<i32>,
    /// Create a temporary key valid for this many seconds.
    pub temp_expires_in: Option<i32>,
    /// Timeout for each server answer.
    pub step_timeout: Duration,
    /// Times to start over when the server answers `dh_gen_fail`.
    pub restarts: u8,
}

impl Default for AuthKeyOpts {
    fn default() -> Self {
        Self {
            dc: None,
            temp_expires_in: None,
            step_timeout: Duration::from_secs(10),
            restarts: 5,
        }
    }
}

/// Why creating the auth key failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuthKeyError {
    /// The connection failed.
    #[error("connection error: {0}")]
    Io(#[from] io::Error),
    /// The server took too long to answer.
    #[error("timed out waiting for the server")]
    Timeout,
    /// The server sent a transport error code.
    #[error("transport error {0}")]
    Transport(i32),
    /// A plain message was malformed.
    #[error(transparent)]
    Plain(#[from] PlainError),
    /// A handshake check failed.
    #[error(transparent)]
    Handshake(#[from] HandshakeError),
    /// The server kept failing the DH exchange.
    #[error("the server rejected the key exchange too many times")]
    TooManyRestarts,
}

struct Plain<'a, R, W> {
    r: &'a mut R,
    w: &'a mut W,
    ids: MsgIdGenerator,
    timeout: Duration,
}

impl<R: FrameRead, W: FrameWrite> Plain<'_, R, W> {
    async fn call(&mut self, body: &[u8]) -> Result<Vec<u8>, AuthKeyError> {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let packet = plain::pack(self.ids.next(since_epoch), body)?;
        self.w.send(&packet).await?;
        let frame = tokio::time::timeout(self.timeout, self.r.recv())
            .await
            .map_err(|_| AuthKeyError::Timeout)??;
        match frame {
            Frame::Status(code) => Err(AuthKeyError::Transport(code)),
            Frame::Packet(p) => match plain::unpack(&p) {
                Ok(m) => Ok(m.body.to_vec()),
                Err(PlainError::TransportStatus(code)) => Err(AuthKeyError::Transport(code)),
                Err(e) => Err(e.into()),
            },
        }
    }
}

fn random<const N: usize>(rng: &mut impl Entropy) -> [u8; N] {
    let mut b = [0u8; N];
    rng.fill(&mut b);
    b
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Runs the DH exchange on an unencrypted connection and returns the new key.
///
/// # Errors
/// See [`AuthKeyError`]. The connection should be dropped after a failure.
pub async fn create_auth_key<R: FrameRead, W: FrameWrite>(
    r: &mut R,
    w: &mut W,
    opts: AuthKeyOpts,
    primes: &mut SafePrimeCache,
) -> Result<Finished, AuthKeyError> {
    create_auth_key_with(r, w, opts, primes, &mut OsEntropy, unix_now).await
}

/// [`create_auth_key`] with explicit randomness and clock (for tests).
///
/// # Errors
/// See [`AuthKeyError`].
pub async fn create_auth_key_with<R: FrameRead, W: FrameWrite>(
    r: &mut R,
    w: &mut W,
    opts: AuthKeyOpts,
    primes: &mut SafePrimeCache,
    rng: &mut impl Entropy,
    unix_now: impl Fn() -> i64,
) -> Result<Finished, AuthKeyError> {
    let mut conn = Plain {
        r,
        w,
        ids: MsgIdGenerator::new(),
        timeout: opts.step_timeout,
    };
    for attempt in 0..=opts.restarts {
        if attempt > 0 {
            tracing::info!(attempt, "restarting the key exchange");
        }
        let (req, s1) = handshake::step1(random(rng));
        let res_pq = conn.call(&req).await?;
        let step2_opts = Step2Options {
            dc: opts.dc,
            temp_expires_in: opts.temp_expires_in,
            extra_keys: &[],
        };
        let (req, s2) =
            handshake::step2(s1, &res_pq, &random::<STEP2_RANDOM_LEN>(rng), &step2_opts)?;
        let dh_params = conn.call(&req).await?;
        let (mut req, mut s3) = handshake::step3(
            s2,
            &dh_params,
            &random::<STEP3_RANDOM_LEN>(rng),
            unix_now(),
            primes,
        )?;
        loop {
            let answer = conn.call(&req).await?;
            match handshake::finish(s3, &answer)? {
                Outcome::Done(done) => return Ok(done),
                Outcome::Retry(state) => {
                    (req, s3) = handshake::retry(state, &random::<STEP3_RANDOM_LEN>(rng))?;
                }
                Outcome::Restart => break,
            }
        }
    }
    Err(AuthKeyError::TooManyRestarts)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::string_slice,
    clippy::cast_possible_wrap,
    clippy::arithmetic_side_effects
)]
mod tests {
    use std::collections::VecDeque;

    use tokio::sync::mpsc;

    use super::*;

    const VECTORS: &str = include_str!("../../tg-mtproto/tests/handshake_replay.rs");

    fn constant(name: &str) -> Vec<u8> {
        let start = VECTORS.find(&format!("const {name}: &str = \"")).unwrap();
        let rest = &VECTORS[start..];
        let open = rest.find('"').unwrap() + 1;
        let close = open + rest[open..].find('"').unwrap();
        let hex = &rest[open..close];
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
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

    #[tokio::test]
    async fn replays_recorded_handshake() {
        let (to_client, from_server) = mpsc::channel(4);
        let (to_server, mut from_client) = mpsc::channel::<Vec<u8>>(4);
        let server = tokio::spawn(async move {
            for (i, (req, resp)) in [
                ("STEP1_REQUEST", "STEP1_RESPONSE"),
                ("STEP2_REQUEST", "STEP2_RESPONSE"),
                ("STEP3_REQUEST", "STEP3_RESPONSE"),
            ]
            .into_iter()
            .enumerate()
            {
                let got = from_client.recv().await.unwrap();
                let msg = got[20..].to_vec();
                assert_eq!(msg, constant(req), "request {i}");
                let body = constant(resp);
                let mut p = 0i64.to_le_bytes().to_vec();
                p.extend_from_slice(
                    &(((1_693_436_740i64) << 32) | 1 | ((i as i64 + 1) << 2)).to_le_bytes(),
                );
                p.extend_from_slice(&i32::try_from(body.len()).unwrap().to_le_bytes());
                p.extend_from_slice(&body);
                to_client.send(Frame::Packet(p)).await.unwrap();
            }
        });
        let mut chunks: VecDeque<Vec<u8>> = [
            constant("STEP1_RANDOM"),
            constant("STEP2_RANDOM"),
            constant("STEP3_RANDOM"),
        ]
        .into();
        let mut rng = |buf: &mut [u8]| {
            let chunk = chunks.pop_front().unwrap();
            buf.fill(0);
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
        };
        let mut primes = SafePrimeCache::new();
        let done = create_auth_key_with(
            &mut Read(from_server),
            &mut Write(to_server),
            AuthKeyOpts::default(),
            &mut primes,
            &mut rng,
            || 1_693_436_740,
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(
            done.auth_key.as_bytes().to_vec(),
            constant("EXPECTED_AUTH_KEY")
        );
        assert_eq!(done.first_salt, 4_459_407_212_920_268_508);
        assert_eq!(done.time_offset, 0);
    }

    #[tokio::test]
    async fn transport_errors_and_timeouts() {
        let (to_client, from_server) = mpsc::channel(4);
        let (to_server, _keep) = mpsc::channel::<Vec<u8>>(4);
        to_client.send(Frame::Status(-404)).await.unwrap();
        let mut primes = SafePrimeCache::new();
        let mut r = Read(from_server);
        let mut w = Write(to_server);
        let err = create_auth_key(&mut r, &mut w, AuthKeyOpts::default(), &mut primes).await;
        assert!(matches!(err, Err(AuthKeyError::Transport(-404))));
        let opts = AuthKeyOpts {
            step_timeout: Duration::from_millis(10),
            ..AuthKeyOpts::default()
        };
        let err = create_auth_key(&mut r, &mut w, opts, &mut primes).await;
        assert!(matches!(err, Err(AuthKeyError::Timeout)));
    }
}
