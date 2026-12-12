//! Async connections: a byte stream with optional fake-TLS and obfuscation layers and a codec on
//! top, exposed as whole MTProto payloads.
//!
//! Read path: socket → [TLS record unwrap] → [AES-CTR decrypt] → codec. Write path is the
//! reverse. Each direction keeps its own buffers, so a [`Connection`] can be split into a
//! [`ConnectionReader`] and a [`ConnectionWriter`] for separate reader and writer tasks.

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Buf, BytesMut};
use tg_crypto::AesCtr;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use crate::codec::{DEFAULT_MAX_FRAME_LEN, Frame, FrameDecoder, FrameEncoder, TransportKind};
use crate::error::{NetError, ObfuscationError};
use crate::faketls::{self, RecordReader, RecordWriter};
use crate::mtproxy::MtProxySecret;
use crate::obfuscation::Obfuscator;

/// Bytes reserved per socket read.
const READ_CHUNK: usize = 16 * 1024;

/// Obfuscated2 parameters.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObfuscationSetup {
    /// DC id for header bytes 60..62 (required by MTProxy, optional otherwise).
    pub dc_id: Option<i16>,
    /// MTProxy key mixed into both stream keys.
    pub secret: Option<[u8; 16]>,
}

/// Fake-TLS parameters (`ee` MTProxy secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeTlsSetup {
    /// The 16-byte secret key.
    pub key: [u8; 16],
    /// Domain put into the client hello SNI.
    pub domain: String,
}

/// The layers to stack on top of a raw byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSetup {
    /// Framing.
    pub kind: TransportKind,
    /// Obfuscated2, if any.
    pub obfuscation: Option<ObfuscationSetup>,
    /// Fake-TLS, if any. Requires obfuscation.
    pub fake_tls: Option<FakeTlsSetup>,
    /// Largest accepted incoming payload.
    pub max_frame_len: usize,
}

impl StreamSetup {
    /// Framing only, no obfuscation (the usual setup for [`TransportKind::Full`]).
    #[must_use]
    pub fn plain(kind: TransportKind) -> Self {
        Self {
            kind,
            obfuscation: None,
            fake_tls: None,
            max_frame_len: DEFAULT_MAX_FRAME_LEN,
        }
    }

    /// Obfuscated2 without a secret.
    #[must_use]
    pub fn obfuscated(kind: TransportKind, dc_id: Option<i16>) -> Self {
        Self {
            obfuscation: Some(ObfuscationSetup {
                dc_id,
                secret: None,
            }),
            ..Self::plain(kind)
        }
    }

    /// The layers an MTProxy with `secret` needs for a connection to `dc_id`.
    #[must_use]
    pub fn mtproxy(secret: &MtProxySecret, requested: TransportKind, dc_id: i16) -> Self {
        Self {
            obfuscation: Some(ObfuscationSetup {
                dc_id: Some(dc_id),
                secret: Some(*secret.key()),
            }),
            fake_tls: secret.fake_tls_domain().map(|domain| FakeTlsSetup {
                key: *secret.key(),
                domain: domain.to_owned(),
            }),
            ..Self::plain(secret.transport_for(requested))
        }
    }

    fn validate(&self) -> Result<(), NetError> {
        if self.obfuscation.is_some() && self.kind.obfuscation_tag().is_none() {
            return Err(NetError::InvalidSetup(
                "the full transport cannot be obfuscated",
            ));
        }
        if self.fake_tls.is_some() && self.obfuscation.is_none() {
            return Err(NetError::InvalidSetup("fake-TLS requires obfuscation"));
        }
        Ok(())
    }
}

/// Incoming half of the layer stack, independent of the socket.
struct ReadState {
    decoder: FrameDecoder,
    decryptor: Option<AesCtr>,
    tls: Option<RecordReader>,
    /// Bytes still wrapped in TLS records (fake-TLS only).
    raw: BytesMut,
    /// Decrypted stream bytes waiting for the decoder.
    plain: BytesMut,
    eof: bool,
}

impl ReadState {
    /// Returns the next frame. Cancel-safe: bytes are only moved out of the socket by a
    /// completed read, and everything after that is synchronous.
    async fn recv<R>(&mut self, io: &mut R) -> Result<Frame, NetError>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        loop {
            if let Some(frame) = self.decoder.decode_buf(&mut self.plain)? {
                return Ok(frame);
            }
            if self.eof {
                return match self.decoder.decode_eof(&self.plain) {
                    Some(code) => {
                        self.plain.clear();
                        Ok(Frame::Status(code))
                    }
                    None => Err(NetError::Closed),
                };
            }
            self.fill(io).await?;
        }
    }

    /// One socket read. Returns the number of bytes read (0 at end of stream). Cancel-safe.
    async fn fill<R>(&mut self, io: &mut R) -> Result<usize, NetError>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        let n = if self.tls.is_some() {
            self.raw.reserve(READ_CHUNK);
            io.read_buf(&mut self.raw).await?
        } else {
            self.plain.reserve(READ_CHUNK);
            io.read_buf(&mut self.plain).await?
        };
        if n == 0 {
            self.eof = true;
        } else {
            self.ingest(n)?;
        }
        Ok(n)
    }

    /// Processes `n` bytes just appended to `plain` (or everything in `raw` with fake-TLS).
    fn ingest(&mut self, n: usize) -> Result<(), NetError> {
        let start = match &mut self.tls {
            Some(tls) => {
                let start = self.plain.len();
                tls.unwrap(&mut self.raw, &mut self.plain)?;
                start
            }
            None => self.plain.len().saturating_sub(n),
        };
        if let (Some(dec), Some(fresh)) = (&mut self.decryptor, self.plain.get_mut(start..)) {
            dec.apply_keystream(fresh)
                .map_err(|_| ObfuscationError::KeystreamExhausted)?;
        }
        Ok(())
    }

    /// Feeds bytes that were read from the socket before this state existed.
    fn push_initial(&mut self, initial: &[u8]) -> Result<(), NetError> {
        if self.tls.is_some() {
            self.raw.extend_from_slice(initial);
            self.ingest(0)
        } else {
            self.plain.extend_from_slice(initial);
            self.ingest(initial.len())
        }
    }
}

/// Outgoing half of the layer stack, independent of the socket.
struct WriteState {
    encoder: FrameEncoder,
    encryptor: Option<AesCtr>,
    tls: Option<RecordWriter>,
    /// Encrypted bytes waiting to be wrapped into TLS records (fake-TLS only).
    staged: BytesMut,
    /// Wire bytes waiting to be written.
    out: BytesMut,
}

impl WriteState {
    fn stage(&mut self, payload: &[u8]) -> Result<(), NetError> {
        let target = if self.tls.is_some() {
            &mut self.staged
        } else {
            &mut self.out
        };
        let start = target.len();
        self.encoder.encode(payload, target, &mut fill_random)?;
        if let (Some(enc), Some(fresh)) = (&mut self.encryptor, target.get_mut(start..)) {
            enc.apply_keystream(fresh)
                .map_err(|_| ObfuscationError::KeystreamExhausted)?;
        }
        if let Some(tls) = &mut self.tls {
            tls.wrap(&self.staged, &mut self.out);
            self.staged.clear();
        }
        Ok(())
    }

    /// Writes everything queued. Cancel-safe in the sense that unwritten bytes stay queued for
    /// the next flush; nothing is written twice.
    async fn flush<W>(&mut self, io: &mut W) -> Result<(), NetError>
    where
        W: AsyncWrite + Unpin,
    {
        while !self.out.is_empty() {
            let n = io.write_buf(&mut self.out).await?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero).into());
            }
        }
        io.flush().await?;
        Ok(())
    }

    async fn send<W>(&mut self, io: &mut W, payload: &[u8]) -> Result<(), NetError>
    where
        W: AsyncWrite + Unpin,
    {
        self.stage(payload)?;
        self.flush(io).await
    }
}

// Buffers hold decrypted traffic, so only their sizes are shown.
impl core::fmt::Debug for ReadState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReadState")
            .field("kind", &self.decoder.kind())
            .field("obfuscated", &self.decryptor.is_some())
            .field("fake_tls", &self.tls.is_some())
            .field("buffered", &self.plain.len())
            .field("eof", &self.eof)
            .finish_non_exhaustive()
    }
}

impl core::fmt::Debug for WriteState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WriteState")
            .field("kind", &self.encoder.kind())
            .field("obfuscated", &self.encryptor.is_some())
            .field("fake_tls", &self.tls.is_some())
            .field("queued", &self.out.len())
            .finish_non_exhaustive()
    }
}

/// A framed, optionally obfuscated connection over `S`.
#[derive(Debug)]
pub struct Connection<S> {
    io: S,
    reader: ReadState,
    writer: WriteState,
}

impl<S> Connection<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Performs the fake-TLS handshake (if configured), sends the obfuscated2 header (if
    /// configured) and returns a connection ready for [`send`](Self::send) and
    /// [`recv`](Self::recv).
    ///
    /// With fake-TLS the obfuscated header is held back and sent in the same TLS record as the
    /// first payload.
    ///
    /// Not cancel-safe and applies no timeout of its own; the caller should wrap it in one (the
    /// [`Connector`] does).
    ///
    /// # Errors
    /// [`NetError::InvalidSetup`] for impossible layer combinations, otherwise I/O and handshake
    /// errors.
    pub async fn establish(io: S, setup: StreamSetup) -> Result<Self, NetError> {
        Self::establish_with(io, setup, &[]).await
    }

    /// Like [`establish`](Self::establish), for a stream from which `initial` bytes were already
    /// read (for example past the end of an HTTP proxy response).
    ///
    /// # Errors
    /// See [`establish`](Self::establish).
    pub async fn establish_with(
        mut io: S,
        setup: StreamSetup,
        initial: &[u8],
    ) -> Result<Self, NetError> {
        setup.validate()?;
        let mut raw = BytesMut::new();
        let mut initial = initial;
        let tls = match &setup.fake_tls {
            Some(ft) => {
                raw.extend_from_slice(initial);
                initial = &[];
                tls_handshake(&mut io, ft, &mut raw).await?;
                true
            }
            None => false,
        };

        let obfuscator = match (&setup.obfuscation, setup.kind.obfuscation_tag()) {
            (Some(o), Some(tag)) => Some(Obfuscator::generate(
                &mut fill_random,
                tag,
                o.dc_id,
                o.secret.as_ref(),
            )?),
            _ => None,
        };
        let (header, encryptor, decryptor) = match obfuscator {
            Some(o) => (Some(o.header), Some(o.encryptor), Some(o.decryptor)),
            None => (None, None, None),
        };

        let mut writer = WriteState {
            encoder: FrameEncoder::new(setup.kind, header.is_some()),
            encryptor,
            tls: tls.then(RecordWriter::new),
            staged: BytesMut::new(),
            out: BytesMut::new(),
        };
        if let Some(header) = header {
            if tls {
                writer.staged.extend_from_slice(&header);
            } else {
                writer.out.extend_from_slice(&header);
            }
        }
        let mut reader = ReadState {
            decoder: FrameDecoder::new(setup.kind, setup.max_frame_len),
            decryptor,
            tls: tls.then(RecordReader::new),
            raw,
            plain: BytesMut::new(),
            eof: false,
        };
        reader.push_initial(initial)?;

        let mut conn = Self { io, reader, writer };
        if !conn.writer.out.is_empty() {
            conn.flush().await?;
        }
        Ok(conn)
    }

    /// Frames, encrypts and writes one payload, then flushes.
    ///
    /// Cancel safety: if the future is dropped after the frame was queued, the remaining bytes
    /// stay queued and go out with the next `send` or [`flush`](Self::flush), so the stream
    /// never gets a partial frame followed by a different one. The dropped frame is still
    /// delivered in that case.
    ///
    /// # Errors
    /// [`NetError::Transport`] for payloads the codec cannot frame, I/O errors otherwise.
    pub async fn send(&mut self, payload: &[u8]) -> Result<(), NetError> {
        self.writer.send(&mut self.io, payload).await
    }

    /// Writes any queued bytes. Cancel-safe.
    ///
    /// # Errors
    /// I/O errors.
    pub async fn flush(&mut self) -> Result<(), NetError> {
        self.writer.flush(&mut self.io).await
    }

    /// Receives the next payload or status code.
    ///
    /// Cancel-safe: partially received frames stay buffered and the next call continues from
    /// there.
    ///
    /// # Errors
    /// [`NetError::Closed`] at end of stream, framing and I/O errors otherwise. After an error
    /// the connection should be dropped.
    pub async fn recv(&mut self) -> Result<Frame, NetError> {
        self.reader.recv(&mut self.io).await
    }

    /// Waits up to `wait` for the peer to close the connection, which is how MTProxy servers
    /// reject a header they do not accept. Data arriving in the meantime is kept for
    /// [`recv`](Self::recv). Cancel-safe.
    ///
    /// # Errors
    /// [`NetError::ProxyClosed`] if the peer closed the stream.
    pub async fn probe_eof(&mut self, wait: Duration) -> Result<(), NetError> {
        match tokio::time::timeout(wait, self.reader.fill(&mut self.io)).await {
            Err(_) | Ok(Ok(1..)) => Ok(()),
            Ok(Ok(0)) => Err(NetError::ProxyClosed),
            Ok(Err(e)) => Err(e),
        }
    }

    /// The codec in use.
    #[must_use]
    pub fn kind(&self) -> TransportKind {
        self.writer.encoder.kind()
    }

    /// The underlying stream.
    #[must_use]
    pub fn get_ref(&self) -> &S {
        &self.io
    }

    /// Splits into independently usable halves (through [`tokio::io::split`]).
    #[must_use]
    pub fn into_split(
        self,
    ) -> (
        ConnectionReader<ReadHalf<S>>,
        ConnectionWriter<WriteHalf<S>>,
    ) {
        let (r, w) = tokio::io::split(self.io);
        (
            ConnectionReader {
                io: r,
                state: self.reader,
            },
            ConnectionWriter {
                io: w,
                state: self.writer,
            },
        )
    }
}

impl Connection<TcpStream> {
    /// Splits a TCP connection into owned halves without any locking between them.
    #[must_use]
    pub fn into_tcp_split(
        self,
    ) -> (
        ConnectionReader<OwnedReadHalf>,
        ConnectionWriter<OwnedWriteHalf>,
    ) {
        let (r, w) = self.io.into_split();
        (
            ConnectionReader {
                io: r,
                state: self.reader,
            },
            ConnectionWriter {
                io: w,
                state: self.writer,
            },
        )
    }
}

/// Receiving half of a split [`Connection`].
#[derive(Debug)]
pub struct ConnectionReader<R> {
    io: R,
    state: ReadState,
}

impl<R: AsyncRead + Unpin> ConnectionReader<R> {
    /// See [`Connection::recv`]. Cancel-safe.
    ///
    /// # Errors
    /// See [`Connection::recv`].
    pub async fn recv(&mut self) -> Result<Frame, NetError> {
        self.state.recv(&mut self.io).await
    }
}

/// Sending half of a split [`Connection`].
#[derive(Debug)]
pub struct ConnectionWriter<W> {
    io: W,
    state: WriteState,
}

impl<W: AsyncWrite + Unpin> ConnectionWriter<W> {
    /// See [`Connection::send`] (including its cancel-safety notes).
    ///
    /// # Errors
    /// See [`Connection::send`].
    pub async fn send(&mut self, payload: &[u8]) -> Result<(), NetError> {
        self.state.send(&mut self.io, payload).await
    }

    /// See [`Connection::flush`]. Cancel-safe.
    ///
    /// # Errors
    /// I/O errors.
    pub async fn flush(&mut self) -> Result<(), NetError> {
        self.state.flush(&mut self.io).await
    }

    /// Flushes and shuts down the write direction. Not cancel-safe.
    ///
    /// # Errors
    /// I/O errors.
    pub async fn shutdown(&mut self) -> Result<(), NetError> {
        self.state.flush(&mut self.io).await?;
        self.io.shutdown().await?;
        Ok(())
    }
}

/// Fills `buf` from the thread-local CSPRNG.
fn fill_random(buf: &mut [u8]) {
    rand::fill(buf);
}

/// Client side of the fake-TLS handshake. Leaves any bytes past the server response in `raw`.
async fn tls_handshake<S>(
    io: &mut S,
    setup: &FakeTlsSetup,
    raw: &mut BytesMut,
) -> Result<(), NetError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX));
    let hello = faketls::build_client_hello(&setup.key, &setup.domain, now, &mut fill_random)?;
    io.write_all(&hello.bytes).await?;
    io.flush().await?;
    loop {
        if let Some(total) = faketls::server_hello_len(raw)? {
            let response = raw.get(..total).unwrap_or_default();
            faketls::verify_server_hello(&setup.key, &hello.client_random, response)?;
            raw.advance(total);
            return Ok(());
        }
        raw.reserve(READ_CHUNK);
        if io.read_buf(raw).await? == 0 {
            return Err(NetError::Closed);
        }
    }
}

#[cfg(test)]
mod tests;
