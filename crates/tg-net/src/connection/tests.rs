#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::panic
)]

use std::net::SocketAddr;
use std::time::Duration;

use bytes::{Buf, BytesMut};
use tg_crypto::AesCtr;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, duplex};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::*;
use crate::codec::FrameDecoder;
use crate::connector::{ConnectOptions, Connector};
use crate::dc::DcEndpoint;
use crate::faketls::{
    RecordReader, RecordWriter, build_server_hello, client_hello_len, verify_client_hello,
};
use crate::obfuscation::{HEADER_LEN, accept_header};
use crate::proxy::{Credentials, Proxy};

/// Payload the server answers with a `-404` status frame. Shaped like an encrypted envelope
/// (24 + 16 bytes) so padded intermediate trimming leaves it intact.
const CMD_STATUS: [u8; 40] = [0xff; 40];
/// Payload after which the server closes the connection.
const CMD_CLOSE: [u8; 40] = [0xfe; 40];

/// How the fake server expects the client to talk.
#[derive(Clone)]
struct ServerSpec {
    /// Codec for unobfuscated connections (read from the init tag otherwise).
    plain_kind: Option<TransportKind>,
    secret: Option<[u8; 16]>,
    tls: bool,
    /// Key the server signs its hello with (defaults to `secret`).
    tls_server_key: Option<[u8; 16]>,
    expect_dc: Option<i16>,
}

impl ServerSpec {
    fn plain(kind: TransportKind) -> Self {
        Self {
            plain_kind: Some(kind),
            secret: None,
            tls: false,
            tls_server_key: None,
            expect_dc: None,
        }
    }

    fn obfuscated() -> Self {
        Self {
            plain_kind: None,
            ..Self::plain(TransportKind::Full)
        }
    }

    fn mtproxy(secret: &MtProxySecret, dc: i16) -> Self {
        Self {
            plain_kind: None,
            secret: Some(*secret.key()),
            tls: secret.fake_tls_domain().is_some(),
            tls_server_key: None,
            expect_dc: Some(dc),
        }
    }
}

/// Server side of the layer stack, built from the crate's own sans-IO pieces.
struct ServerIo<S> {
    io: S,
    raw: BytesMut,
    plain: BytesMut,
    dec: Option<AesCtr>,
    enc: Option<AesCtr>,
    tls_r: Option<RecordReader>,
    tls_w: Option<RecordWriter>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> ServerIo<S> {
    async fn fill(&mut self) -> bool {
        let n = self.io.read_buf(&mut self.raw).await.unwrap_or(0);
        if n == 0 {
            return false;
        }
        let start = self.plain.len();
        if let Some(r) = &mut self.tls_r {
            r.unwrap(&mut self.raw, &mut self.plain).unwrap();
        } else {
            self.plain.extend_from_slice(&self.raw);
            self.raw.clear();
        }
        if let Some(dec) = &mut self.dec {
            dec.apply_keystream(&mut self.plain[start..]).unwrap();
        }
        true
    }

    async fn take(&mut self, n: usize) -> Option<Vec<u8>> {
        while self.plain.len() < n {
            if !self.fill().await {
                return None;
            }
        }
        Some(self.plain.split_to(n).to_vec())
    }

    async fn write(&mut self, mut data: Vec<u8>) {
        if let Some(enc) = &mut self.enc {
            enc.apply_keystream(&mut data).unwrap();
        }
        let mut out = BytesMut::new();
        match &mut self.tls_w {
            Some(w) => w.wrap(&data, &mut out),
            None => out.extend_from_slice(&data),
        }
        let _ = self.io.write_all(&out).await;
    }
}

/// Echoes every payload back until the client goes away. Returns the number of echoed frames.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(io: S, spec: ServerSpec) -> usize {
    let mut s = ServerIo {
        io,
        raw: BytesMut::new(),
        plain: BytesMut::new(),
        dec: None,
        enc: None,
        tls_r: None,
        tls_w: None,
    };

    if spec.tls {
        let key = spec.secret.expect("fake-TLS needs a key");
        let total = loop {
            if let Some(n) = client_hello_len(&s.raw).unwrap() {
                break n;
            }
            assert!(s.io.read_buf(&mut s.raw).await.unwrap() > 0);
        };
        let (client_random, _time) = verify_client_hello(&key, &s.raw[..total]).unwrap();
        s.raw.advance(total);
        let sign_key = spec.tls_server_key.unwrap_or(key);
        let mut fill = |b: &mut [u8]| b.fill(0x42);
        let hello = build_server_hello(&sign_key, &client_random, 90, &mut fill).unwrap();
        s.io.write_all(&hello).await.unwrap();
        // The client's change cipher spec precedes its first record.
        while s.raw.len() < 6 {
            if s.io.read_buf(&mut s.raw).await.unwrap() == 0 {
                return 0;
            }
        }
        assert_eq!(&s.raw[..6], &[0x14, 0x03, 0x03, 0x00, 0x01, 0x01]);
        s.raw.advance(6);
        s.tls_r = Some(RecordReader::new());
        s.tls_w = Some(RecordWriter::server());
        // Move anything already buffered through the record reader.
        let mut raw = std::mem::take(&mut s.raw);
        s.tls_r
            .as_mut()
            .unwrap()
            .unwrap(&mut raw, &mut s.plain)
            .unwrap();
        s.raw = raw;
    }

    let kind = if let Some(kind) = spec.plain_kind {
        let tag = kind.init_tag();
        if !tag.is_empty() {
            let Some(got) = s.take(tag.len()).await else {
                return 0;
            };
            assert_eq!(got, tag);
        }
        kind
    } else {
        let Some(header) = s.take(HEADER_LEN).await else {
            return 0;
        };
        let header: [u8; HEADER_LEN] = header.try_into().unwrap();
        let mut accepted = accept_header(&header, spec.secret.as_ref()).unwrap();
        if let Some(dc) = spec.expect_dc {
            assert_eq!(accepted.dc_id, dc);
        }
        // Bytes that arrived together with the header are still encrypted.
        accepted.decryptor.apply_keystream(&mut s.plain).unwrap();
        s.dec = Some(accepted.decryptor);
        s.enc = Some(accepted.encryptor);
        TransportKind::from_obfuscation_tag(accepted.tag).expect("known tag")
    };

    let mut decoder = FrameDecoder::new(kind, DEFAULT_MAX_FRAME_LEN);
    let mut encoder = FrameEncoder::new(kind, true);
    let mut echoed = 0;
    loop {
        let frame = loop {
            if let Some(f) = decoder.decode_buf(&mut s.plain).unwrap() {
                break f;
            }
            if !s.fill().await {
                return echoed;
            }
        };
        let Frame::Payload(payload) = frame else {
            panic!("client sent a status frame");
        };
        if payload[..] == CMD_CLOSE {
            return echoed;
        }
        let mut out = BytesMut::new();
        if payload[..] == CMD_STATUS {
            match kind {
                TransportKind::Full => {
                    for _ in 0..3 {
                        out.extend_from_slice(&(-404i32).to_le_bytes());
                    }
                }
                TransportKind::Abridged => {
                    out.extend_from_slice(&[1]);
                    out.extend_from_slice(&(-404i32).to_le_bytes());
                }
                _ => {
                    out.extend_from_slice(&4u32.to_le_bytes());
                    out.extend_from_slice(&(-404i32).to_le_bytes());
                }
            }
        } else {
            encoder
                .encode(&payload, &mut out, &mut |b: &mut [u8]| b.fill(7))
                .unwrap();
        }
        s.write(out.to_vec()).await;
        echoed += 1;
    }
}

/// A plain-message envelope (zero auth key id) with an `n`-byte body, so padded intermediate
/// trimming is exact.
fn envelope(n: usize, fill: u8) -> Vec<u8> {
    let mut p = vec![0u8; 20 + n];
    p[8..16].copy_from_slice(&0x5e0b_8000_0000_0004u64.to_le_bytes());
    p[16..20].copy_from_slice(&(n as u32).to_le_bytes());
    p[20..].fill(fill);
    p
}

async fn exercise<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>) {
    for (i, n) in [0usize, 4, 100, 1000, 20_000, 70_000]
        .into_iter()
        .enumerate()
    {
        let payload = envelope(n, i as u8);
        conn.send(&payload).await.unwrap();
        let frame = conn.recv().await.unwrap();
        assert_eq!(frame, Frame::Payload(payload.into()), "size {n}");
    }
    conn.send(&CMD_STATUS).await.unwrap();
    assert_eq!(conn.recv().await.unwrap(), Frame::Status(-404));
}

#[tokio::test]
async fn every_layer_combination_over_duplex() {
    let dd = MtProxySecret::parse("dd000102030405060708090a0b0c0d0e0f").unwrap();
    let simple = MtProxySecret::parse("000102030405060708090a0b0c0d0e0f").unwrap();
    let ee =
        MtProxySecret::parse("ee000102030405060708090a0b0c0d0e0f6578616d706c652e636f6d").unwrap();

    let mut cases: Vec<(StreamSetup, ServerSpec)> = Vec::new();
    for kind in [
        TransportKind::Full,
        TransportKind::Abridged,
        TransportKind::Intermediate,
        TransportKind::PaddedIntermediate,
    ] {
        cases.push((StreamSetup::plain(kind), ServerSpec::plain(kind)));
        if kind != TransportKind::Full {
            cases.push((
                StreamSetup::obfuscated(kind, None),
                ServerSpec::obfuscated(),
            ));
            cases.push((
                StreamSetup::obfuscated(kind, Some(2)),
                ServerSpec::obfuscated(),
            ));
        }
    }
    for (secret, kind, dc) in [
        (&simple, TransportKind::Abridged, 2),
        (&simple, TransportKind::Full, -4),
        (&dd, TransportKind::Intermediate, 10_002),
        (&ee, TransportKind::Abridged, 5),
    ] {
        cases.push((
            StreamSetup::mtproxy(secret, kind, dc),
            ServerSpec::mtproxy(secret, dc),
        ));
    }

    for (setup, spec) in cases {
        let label = format!("{setup:?}");
        let (client, server) = duplex(8 * 1024);
        let server = tokio::spawn(serve(server, spec));
        let mut conn = Connection::establish(client, setup).await.unwrap();
        exercise(&mut conn).await;
        conn.send(&CMD_CLOSE).await.unwrap();
        assert!(
            matches!(conn.recv().await.unwrap_err(), NetError::Closed),
            "{label}"
        );
        assert_eq!(server.await.unwrap(), 7, "{label}");
    }
}

#[tokio::test]
async fn split_halves_work_in_separate_tasks() {
    let (client, server) = duplex(4096);
    let server = tokio::spawn(serve(server, ServerSpec::obfuscated()));
    let conn = Connection::establish(
        client,
        StreamSetup::obfuscated(TransportKind::Intermediate, None),
    )
    .await
    .unwrap();
    let (mut reader, mut writer) = conn.into_split();
    let reading = tokio::spawn(async move {
        let mut got = Vec::new();
        for _ in 0..50 {
            got.push(reader.recv().await.unwrap());
        }
        got
    });
    for i in 0..50u8 {
        writer.send(&envelope(usize::from(i) * 4, i)).await.unwrap();
    }
    let got = reading.await.unwrap();
    for (i, frame) in got.into_iter().enumerate() {
        assert_eq!(frame, Frame::Payload(envelope(i * 4, i as u8).into()));
    }
    writer.send(&CMD_CLOSE).await.unwrap();
    writer.shutdown().await.unwrap();
    assert_eq!(server.await.unwrap(), 50);
}

#[tokio::test]
async fn recv_is_cancel_safe() {
    let (client, mut server) = duplex(4096);
    let mut conn = Connection::establish(client, StreamSetup::plain(TransportKind::Full))
        .await
        .unwrap();
    let payload = envelope(400, 9);
    let mut enc = FrameEncoder::new(TransportKind::Full, true);
    let mut wire = BytesMut::new();
    enc.encode(&payload, &mut wire, &mut |_: &mut [u8]| {})
        .unwrap();

    // Half a frame, then a cancelled recv, then the rest.
    server.write_all(&wire[..150]).await.unwrap();
    let timed_out = tokio::time::timeout(Duration::from_millis(50), conn.recv()).await;
    assert!(timed_out.is_err());
    server.write_all(&wire[150..]).await.unwrap();
    assert_eq!(conn.recv().await.unwrap(), Frame::Payload(payload.into()));

    // Byte-by-byte with a cancellation after every byte.
    let payload = envelope(64, 3);
    let mut wire = BytesMut::new();
    enc.encode(&payload, &mut wire, &mut |_: &mut [u8]| {})
        .unwrap();
    for b in &wire[..] {
        server.write_all(&[*b]).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(1), conn.recv()).await;
    }
    // The last iteration may already have produced the frame, so send another and accept
    // either outcome without losing bytes.
    let next = envelope(8, 4);
    let mut wire2 = BytesMut::new();
    enc.encode(&next, &mut wire2, &mut |_: &mut [u8]| {})
        .unwrap();
    server.write_all(&wire2).await.unwrap();
    let first = conn.recv().await.unwrap();
    if first == Frame::Payload(payload.clone().into()) {
        assert_eq!(conn.recv().await.unwrap(), Frame::Payload(next.into()));
    } else {
        assert_eq!(first, Frame::Payload(next.into()));
    }
}

#[tokio::test]
async fn status_before_close_and_plain_eof() {
    // The server writes a bare -404 and hangs up without a complete full-transport frame.
    let (client, mut server) = duplex(1024);
    let mut conn = Connection::establish(client, StreamSetup::plain(TransportKind::Full))
        .await
        .unwrap();
    server.write_all(&(-404i32).to_le_bytes()).await.unwrap();
    drop(server);
    assert_eq!(conn.recv().await.unwrap(), Frame::Status(-404));
    assert!(matches!(conn.recv().await.unwrap_err(), NetError::Closed));
}

#[tokio::test]
async fn corrupt_stream_is_an_error() {
    let (client, mut server) = duplex(1024);
    let mut conn = Connection::establish(client, StreamSetup::plain(TransportKind::Full))
        .await
        .unwrap();
    let mut wire = 24u32.to_le_bytes().to_vec();
    wire.extend_from_slice(&[0; 20]);
    server.write_all(&wire).await.unwrap();
    assert!(matches!(
        conn.recv().await.unwrap_err(),
        NetError::Transport(crate::TransportError::BadCrc { .. })
    ));
}

#[tokio::test]
async fn invalid_setups() {
    let (client, _server) = duplex(64);
    let mut setup = StreamSetup::obfuscated(TransportKind::Full, None);
    assert!(matches!(
        Connection::establish(client, setup.clone())
            .await
            .unwrap_err(),
        NetError::InvalidSetup(_)
    ));
    let (client, _server) = duplex(64);
    setup.kind = TransportKind::Abridged;
    setup.obfuscation = None;
    setup.fake_tls = Some(FakeTlsSetup {
        key: [0; 16],
        domain: "a.b".into(),
    });
    assert!(matches!(
        Connection::establish(client, setup).await.unwrap_err(),
        NetError::InvalidSetup(_)
    ));
}

#[tokio::test]
async fn fake_tls_rejects_server_without_key() {
    let ee =
        MtProxySecret::parse("ee000102030405060708090a0b0c0d0e0f6578616d706c652e636f6d").unwrap();
    let mut spec = ServerSpec::mtproxy(&ee, 2);
    spec.tls_server_key = Some([9; 16]);
    let (client, server) = duplex(4096);
    tokio::spawn(serve(server, spec));
    let err = Connection::establish(
        client,
        StreamSetup::mtproxy(&ee, TransportKind::Abridged, 2),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        NetError::FakeTls(crate::FakeTlsError::HmacMismatch)
    ));
}

#[tokio::test]
async fn leftover_bytes_are_decrypted_and_decoded() {
    // Bytes that arrived before the connection object existed (e.g. after an HTTP proxy's
    // response head) must flow through the codec like any other.
    let (client, _server) = duplex(1024);
    let payload = envelope(12, 1);
    let mut enc = FrameEncoder::new(TransportKind::Intermediate, true);
    let mut wire = BytesMut::new();
    enc.encode(&payload, &mut wire, &mut |_: &mut [u8]| {})
        .unwrap();
    let mut conn = Connection::establish_with(
        client,
        StreamSetup::plain(TransportKind::Intermediate),
        &wire,
    )
    .await
    .unwrap();
    assert_eq!(conn.recv().await.unwrap(), Frame::Payload(payload.into()));
}

// ---------------------------------------------------------------------------------------------
// Connector over real TCP sockets.

fn fast_options() -> ConnectOptions {
    ConnectOptions {
        connect_timeout: Duration::from_secs(5),
        mtproxy_probe: Some(Duration::from_millis(100)),
        ..ConnectOptions::default()
    }
}

async fn listener() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    (l, addr)
}

fn endpoint(addr: SocketAddr, dc_id: i16) -> DcEndpoint {
    DcEndpoint { dc_id, addr }
}

#[tokio::test]
async fn connector_direct_full() {
    let (l, addr) = listener().await;
    let server = tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        serve(s, ServerSpec::plain(TransportKind::Full)).await
    });
    let connector = Connector::with_options(None, fast_options());
    let mut conn = connector
        .connect(&endpoint(addr, 2), TransportKind::Full, false)
        .await
        .unwrap();
    assert!(conn.get_ref().nodelay().unwrap());
    exercise(&mut conn).await;

    let (mut reader, mut writer) = conn.into_tcp_split();
    writer.send(&envelope(16, 1)).await.unwrap();
    assert_eq!(
        reader.recv().await.unwrap(),
        Frame::Payload(envelope(16, 1).into())
    );
    writer.send(&CMD_CLOSE).await.unwrap();
    assert_eq!(server.await.unwrap(), 8);
}

#[tokio::test]
async fn connector_direct_obfuscated_and_full_obfuscated_rejected() {
    let (l, addr) = listener().await;
    tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        serve(s, ServerSpec::obfuscated()).await
    });
    let connector = Connector::with_options(None, fast_options());
    let mut conn = connector
        .connect(&endpoint(addr, 2), TransportKind::Abridged, true)
        .await
        .unwrap();
    exercise(&mut conn).await;

    let (_l2, addr2) = listener().await;
    assert!(matches!(
        connector
            .connect(&endpoint(addr2, 2), TransportKind::Full, true)
            .await
            .unwrap_err(),
        NetError::InvalidSetup(_)
    ));
}

#[tokio::test]
async fn connector_through_socks5() {
    let (l, proxy_addr) = listener().await;
    let dc: SocketAddr = "149.154.167.51:443".parse().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        // The proxy terminates the tunnel itself and plays the DC.
        let mut greeting = [0u8; 4];
        s.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 2, 0, 2]);
        s.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0u8; 7];
        s.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x02me\x02pw");
        s.write_all(&[1, 0]).await.unwrap();
        let mut req = [0u8; 10];
        s.read_exact(&mut req).await.unwrap();
        assert_eq!(req, [5, 1, 0, 1, 149, 154, 167, 51, 0x01, 0xbb]);
        s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
        serve(s, ServerSpec::plain(TransportKind::Full)).await
    });
    let proxy = Proxy::Socks5 {
        host: "127.0.0.1".into(),
        port: proxy_addr.port(),
        credentials: Some(Credentials {
            username: "me".into(),
            password: "pw".into(),
        }),
        rdns: true,
    };
    let connector = Connector::with_options(Some(proxy), fast_options());
    let mut conn = connector
        .connect(&endpoint(dc, 2), TransportKind::Full, false)
        .await
        .unwrap();
    exercise(&mut conn).await;
}

#[tokio::test]
async fn connector_through_http_with_early_status() {
    let (l, proxy_addr) = listener().await;
    tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            s.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        assert!(head.starts_with(b"CONNECT 149.154.167.51:443 HTTP/1.1\r\n"));
        // Response head and a transport error in the same packet.
        let mut reply = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        for _ in 0..3 {
            reply.extend_from_slice(&(-429i32).to_le_bytes());
        }
        s.write_all(&reply).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
    });
    let proxy = Proxy::Http {
        host: "localhost".into(),
        port: proxy_addr.port(),
        credentials: None,
    };
    let connector = Connector::with_options(Some(proxy), fast_options());
    let mut conn = connector
        .connect(
            &endpoint("149.154.167.51:443".parse().unwrap(), 2),
            TransportKind::Full,
            false,
        )
        .await
        .unwrap();
    assert_eq!(conn.recv().await.unwrap(), Frame::Status(-429));
}

#[tokio::test]
async fn connector_mtproxy_secure_and_fake_tls() {
    for secret in [
        "dd000102030405060708090a0b0c0d0e0f",
        "7gABAgMEBQYHCAkKCwwNDg9leGFtcGxlLmNvbQ",
    ] {
        let secret = MtProxySecret::parse(secret).unwrap();
        let (l, proxy_addr) = listener().await;
        let spec = ServerSpec::mtproxy(&secret, -10_004);
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            serve(s, spec).await
        });
        let proxy = Proxy::MtProxy {
            host: "127.0.0.1".into(),
            port: proxy_addr.port(),
            secret,
        };
        let connector = Connector::with_options(Some(proxy), fast_options());
        // The DC address is irrelevant with an MTProxy; only the header id matters.
        let mut conn = connector
            .connect(
                &endpoint("10.255.255.1:443".parse().unwrap(), -10_004),
                TransportKind::Full,
                false,
            )
            .await
            .unwrap();
        assert_eq!(conn.kind(), TransportKind::PaddedIntermediate);
        exercise(&mut conn).await;
    }
}

#[tokio::test]
async fn connector_mtproxy_probe_detects_rejection() {
    let (l, proxy_addr) = listener().await;
    tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut header = [0u8; HEADER_LEN];
        s.read_exact(&mut header).await.unwrap();
        // Unknown secret: hang up.
    });
    let proxy = Proxy::MtProxy {
        host: "127.0.0.1".into(),
        port: proxy_addr.port(),
        secret: MtProxySecret::parse("000102030405060708090a0b0c0d0e0f").unwrap(),
    };
    let connector = Connector::with_options(Some(proxy), fast_options());
    let err = connector
        .connect(
            &endpoint("10.255.255.1:443".parse().unwrap(), 2),
            TransportKind::Intermediate,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, NetError::ProxyClosed), "{err:?}");
}

#[tokio::test]
async fn connector_times_out_on_silent_proxy() {
    let (l, proxy_addr) = listener().await;
    let (_keep_tx, keep_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let (_s, _) = l.accept().await.unwrap();
        let _ = keep_rx.await;
    });
    let proxy = Proxy::Socks5 {
        host: "127.0.0.1".into(),
        port: proxy_addr.port(),
        credentials: None,
        rdns: true,
    };
    let options = ConnectOptions {
        connect_timeout: Duration::from_millis(100),
        ..fast_options()
    };
    let connector = Connector::with_options(Some(proxy), options);
    let err = connector
        .connect(
            &endpoint("149.154.167.51:443".parse().unwrap(), 2),
            TransportKind::Full,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, NetError::Timeout(_)), "{err:?}");
}

#[tokio::test]
async fn connector_reports_refused_and_unresolvable() {
    // Bind and drop to get a port that refuses connections.
    let (l, addr) = listener().await;
    drop(l);
    let connector = Connector::with_options(None, fast_options());
    assert!(matches!(
        connector
            .connect(&endpoint(addr, 2), TransportKind::Full, false)
            .await
            .unwrap_err(),
        NetError::Io(_)
    ));

    let proxy = Proxy::Http {
        host: "host.invalid".into(),
        port: 1,
        credentials: None,
    };
    let connector = Connector::with_options(Some(proxy), fast_options());
    let err = connector
        .connect(&endpoint(addr, 2), TransportKind::Full, false)
        .await
        .unwrap_err();
    assert!(
        matches!(err, NetError::Io(_) | NetError::Resolve(_)),
        "{err:?}"
    );
}
