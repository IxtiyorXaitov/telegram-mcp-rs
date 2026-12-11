#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::net::SocketAddr;
use std::sync::LazyLock;

use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

use super::*;
use crate::error::ProxyError;

static V4: LazyLock<TargetAddr> =
    LazyLock::new(|| TargetAddr::Ip("149.154.167.51:443".parse::<SocketAddr>().unwrap()));
static V6: LazyLock<TargetAddr> =
    LazyLock::new(|| TargetAddr::Ip("[2001:67c:4e8:f002::a]:443".parse::<SocketAddr>().unwrap()));

fn v4() -> &'static TargetAddr {
    &V4
}

fn v6() -> &'static TargetAddr {
    &V6
}

fn creds() -> Credentials {
    Credentials {
        username: "user".into(),
        password: "pass".into(),
    }
}

async fn expect(server: &mut DuplexStream, want: &[u8]) {
    let mut got = vec![0u8; want.len()];
    server.read_exact(&mut got).await.unwrap();
    assert_eq!(hex::encode(&got), hex::encode(want));
}

/// After a successful handshake the stream must be positioned exactly at tunnel data.
async fn assert_tunnel_clean(client: &mut DuplexStream, server: &mut DuplexStream) {
    server.write_all(b"tunnel").await.unwrap();
    let mut got = [0u8; 6];
    client.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"tunnel");
}

#[tokio::test]
async fn socks5_no_auth_ipv4() {
    let (mut client, mut server) = duplex(1024);
    let srv = async {
        expect(&mut server, &[5, 1, 0]).await;
        server.write_all(&[5, 0]).await.unwrap();
        expect(&mut server, &[5, 1, 0, 1, 149, 154, 167, 51, 0x01, 0xbb]).await;
        server
            .write_all(&[5, 0, 0, 1, 10, 0, 0, 1, 0x12, 0x34])
            .await
            .unwrap();
        server
    };
    let (res, mut server) = tokio::join!(socks5_connect(&mut client, v4(), None), srv);
    res.unwrap();
    assert_tunnel_clean(&mut client, &mut server).await;
}

#[tokio::test]
async fn socks5_user_pass_ipv6() {
    let (mut client, mut server) = duplex(1024);
    let c = creds();
    let srv = async {
        expect(&mut server, &[5, 2, 0, 2]).await;
        server.write_all(&[5, 2]).await.unwrap();
        expect(&mut server, b"\x01\x04user\x04pass").await;
        server.write_all(&[1, 0]).await.unwrap();
        let mut req = vec![5, 1, 0, 4];
        req.extend_from_slice(
            &"2001:67c:4e8:f002::a"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets(),
        );
        req.extend_from_slice(&[0x01, 0xbb]);
        expect(&mut server, &req).await;
        // Bound address as IPv6.
        let mut reply = vec![5, 0, 0, 4];
        reply.extend_from_slice(&[0xab; 16]);
        reply.extend_from_slice(&[0, 80]);
        server.write_all(&reply).await.unwrap();
        server
    };
    let (res, mut server) = tokio::join!(socks5_connect(&mut client, v6(), Some(&c)), srv);
    res.unwrap();
    assert_tunnel_clean(&mut client, &mut server).await;
}

#[tokio::test]
async fn socks5_domain_target_and_domain_reply() {
    let (mut client, mut server) = duplex(1024);
    let target = TargetAddr::Domain("example.org".into(), 8443);
    let srv = async {
        expect(&mut server, &[5, 1, 0]).await;
        server.write_all(&[5, 0]).await.unwrap();
        let mut req = vec![5, 1, 0, 3, 11];
        req.extend_from_slice(b"example.org");
        req.extend_from_slice(&8443u16.to_be_bytes());
        expect(&mut server, &req).await;
        let mut reply = vec![5, 0, 0, 3, 4];
        reply.extend_from_slice(b"host");
        reply.extend_from_slice(&[0, 1]);
        server.write_all(&reply).await.unwrap();
        server
    };
    let (res, mut server) = tokio::join!(socks5_connect(&mut client, &target, None), srv);
    res.unwrap();
    assert_tunnel_clean(&mut client, &mut server).await;
}

#[tokio::test]
async fn socks5_failures() {
    // Credentials rejected.
    let (mut client, mut server) = duplex(1024);
    let c = creds();
    let srv = async {
        expect(&mut server, &[5, 2, 0, 2]).await;
        server.write_all(&[5, 2, 1, 1]).await.unwrap();
    };
    let (res, ()) = tokio::join!(socks5_connect(&mut client, v4(), Some(&c)), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::AuthFailed));

    // Server insists on auth, none configured.
    for method in [0x02, 0xff] {
        let (mut client, mut server) = duplex(1024);
        let srv = async {
            expect(&mut server, &[5, 1, 0]).await;
            server.write_all(&[5, method]).await.unwrap();
        };
        let (res, ()) = tokio::join!(socks5_connect(&mut client, v4(), None), srv);
        assert!(
            matches!(res.unwrap_err(), ProxyError::AuthRequired),
            "{method}"
        );
    }

    // No acceptable methods even with credentials.
    let (mut client, mut server) = duplex(1024);
    let srv = async {
        expect(&mut server, &[5, 2, 0, 2]).await;
        server.write_all(&[5, 0xff]).await.unwrap();
    };
    let (res, ()) = tokio::join!(socks5_connect(&mut client, v4(), Some(&c)), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::NoAcceptableAuth));

    // CONNECT refused.
    let (mut client, mut server) = duplex(1024);
    let srv = async {
        expect(&mut server, &[5, 1, 0]).await;
        server.write_all(&[5, 0]).await.unwrap();
        expect(&mut server, &[5, 1, 0, 1, 149, 154, 167, 51, 0x01, 0xbb]).await;
        server
            .write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
    };
    let (res, ()) = tokio::join!(socks5_connect(&mut client, v4(), None), srv);
    let err = res.unwrap_err();
    assert!(matches!(err, ProxyError::Socks5(5)));
    assert!(err.to_string().contains("connection refused"));

    // Wrong version and unknown address type.
    let (mut client, mut server) = duplex(1024);
    let srv = async {
        expect(&mut server, &[5, 1, 0]).await;
        server.write_all(&[4, 0]).await.unwrap();
    };
    let (res, ()) = tokio::join!(socks5_connect(&mut client, v4(), None), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::BadReply(_)));

    let (mut client, mut server) = duplex(1024);
    let srv = async {
        expect(&mut server, &[5, 1, 0]).await;
        server.write_all(&[5, 0]).await.unwrap();
        expect(&mut server, &[5, 1, 0, 1, 149, 154, 167, 51, 0x01, 0xbb]).await;
        server.write_all(&[5, 0, 0, 9]).await.unwrap();
    };
    let (res, ()) = tokio::join!(socks5_connect(&mut client, v4(), None), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::BadReply(_)));

    // Proxy hangs up mid-reply.
    let (mut client, mut server) = duplex(1024);
    let srv = async {
        expect(&mut server, &[5, 1, 0]).await;
        server.write_all(&[5]).await.unwrap();
        drop(server);
    };
    let (res, ()) = tokio::join!(socks5_connect(&mut client, v4(), None), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::Io(_)));

    // Oversized credentials never reach the wire.
    let (mut client, _server) = duplex(1024);
    let long = Credentials {
        username: "u".repeat(256),
        password: "p".into(),
    };
    assert!(matches!(
        socks5_connect(&mut client, v4(), Some(&long))
            .await
            .unwrap_err(),
        ProxyError::InvalidField("username")
    ));
}

#[tokio::test]
async fn socks4_and_4a() {
    let (mut client, mut server) = duplex(1024);
    let srv = async {
        expect(&mut server, b"\x04\x01\x01\xbb\x95\x9a\xa7\x33alice\0").await;
        server
            .write_all(&[0, 0x5a, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        server
    };
    let (res, mut server) = tokio::join!(socks4_connect(&mut client, v4(), Some("alice")), srv);
    res.unwrap();
    assert_tunnel_clean(&mut client, &mut server).await;

    let (mut client, mut server) = duplex(1024);
    let target = TargetAddr::Domain("example.org".into(), 80);
    let srv = async {
        expect(
            &mut server,
            b"\x04\x01\x00\x50\x00\x00\x00\x01\0example.org\0",
        )
        .await;
        // Some servers answer with version 4.
        server
            .write_all(&[4, 0x5a, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        server
    };
    let (res, mut server) = tokio::join!(socks4_connect(&mut client, &target, None), srv);
    res.unwrap();
    assert_tunnel_clean(&mut client, &mut server).await;

    // Rejected.
    let (mut client, mut server) = duplex(1024);
    let srv = async {
        let mut req = [0u8; 9];
        server.read_exact(&mut req).await.unwrap();
        server
            .write_all(&[0, 0x5b, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
    };
    let (res, ()) = tokio::join!(socks4_connect(&mut client, v4(), None), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::Socks4(0x5b)));

    // IPv6 cannot be expressed.
    let (mut client, _server) = duplex(1024);
    assert!(matches!(
        socks4_connect(&mut client, v6(), None).await.unwrap_err(),
        ProxyError::UnsupportedTarget
    ));
}

async fn read_request_head(server: &mut DuplexStream) -> String {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        let mut b = [0u8; 1];
        server.read_exact(&mut b).await.unwrap();
        buf.push(b[0]);
    }
    String::from_utf8(buf).unwrap()
}

#[tokio::test]
async fn http_connect_success_with_leftover() {
    let (mut client, mut server) = duplex(4096);
    let c = creds();
    let srv = async {
        let head = read_request_head(&mut server).await;
        assert_eq!(
            head,
            "CONNECT 149.154.167.51:443 HTTP/1.1\r\nHost: 149.154.167.51:443\r\n\
             Proxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n"
        );
        server
            .write_all(b"HTTP/1.1 200 Connection established\r\nVia: test\r\nX-A: b\r\n\r\nEARLY")
            .await
            .unwrap();
        server
    };
    let (res, mut server) = tokio::join!(http_connect(&mut client, v4(), Some(&c)), srv);
    assert_eq!(res.unwrap(), b"EARLY");
    assert_tunnel_clean(&mut client, &mut server).await;
}

#[tokio::test]
async fn http_connect_ipv6_and_split_response() {
    let (mut client, mut server) = duplex(4096);
    let srv = async {
        let head = read_request_head(&mut server).await;
        assert!(head.starts_with("CONNECT [2001:67c:4e8:f002::a]:443 HTTP/1.1\r\n"));
        assert!(!head.contains("Proxy-Authorization"));
        for chunk in [&b"HTTP/1.0 2"[..], b"00 OK\r", b"\n\r", b"\n"] {
            server.write_all(chunk).await.unwrap();
            tokio::task::yield_now().await;
        }
        server
    };
    let (res, mut server) = tokio::join!(http_connect(&mut client, v6(), None), srv);
    assert_eq!(res.unwrap(), b"");
    assert_tunnel_clean(&mut client, &mut server).await;
}

#[tokio::test]
async fn http_connect_failures() {
    type Check = fn(&ProxyError) -> bool;
    let cases: [(&[u8], bool, Check); 5] = [
        (
            b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
            false,
            |e| matches!(e, ProxyError::AuthRequired),
        ),
        (
            b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
            true,
            |e| matches!(e, ProxyError::AuthFailed),
        ),
        (
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
            false,
            |e| matches!(e, ProxyError::Http(502)),
        ),
        (b"SSH-2.0-OpenSSH\r\n\r\n", false, |e| {
            matches!(e, ProxyError::BadReply(_))
        }),
        (b"HTTP/1.1 2x0 OK\r\n\r\n", false, |e| {
            matches!(e, ProxyError::BadReply(_))
        }),
    ];
    for (reply, with_creds, check) in cases {
        let (mut client, mut server) = duplex(4096);
        let c = creds();
        let srv = async {
            read_request_head(&mut server).await;
            server.write_all(reply).await.unwrap();
        };
        let creds = with_creds.then_some(&c);
        let (res, ()) = tokio::join!(http_connect(&mut client, v4(), creds), srv);
        let err = res.unwrap_err();
        assert!(check(&err), "{err:?}");
    }

    // Endless head.
    let (mut client, mut server) = duplex(64 * 1024);
    let srv = async {
        read_request_head(&mut server).await;
        let _ = server.write_all(&vec![b'a'; 20_000]).await;
    };
    let (res, ()) = tokio::join!(http_connect(&mut client, v4(), None), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::BadReply(_)));

    // Closed before the head ends.
    let (mut client, mut server) = duplex(4096);
    let srv = async {
        read_request_head(&mut server).await;
        server.write_all(b"HTTP/1.1 200 OK\r\n").await.unwrap();
        drop(server);
    };
    let (res, ()) = tokio::join!(http_connect(&mut client, v4(), None), srv);
    assert!(matches!(res.unwrap_err(), ProxyError::Io(_)));

    // Header injection through the target is refused.
    let (mut client, _server) = duplex(4096);
    let target = TargetAddr::Domain("a\r\nX: y".into(), 1);
    assert!(matches!(
        http_connect(&mut client, &target, None).await.unwrap_err(),
        ProxyError::InvalidField(_)
    ));
}

#[tokio::test]
async fn open_tunnel_resolves_locally_without_rdns() {
    let proxy = Proxy::Socks4 {
        host: "proxy".into(),
        port: 1080,
        user_id: None,
        rdns: false,
    };
    let (mut client, mut server) = duplex(1024);
    let target = TargetAddr::Domain("localhost".into(), 80);
    let srv = async {
        // Plain SOCKS4 with the locally resolved IPv4 address, not SOCKS 4a.
        expect(&mut server, b"\x04\x01\x00\x50\x7f\x00\x00\x01\0").await;
        server
            .write_all(&[0, 0x5a, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
    };
    let (res, ()) = tokio::join!(crate::open_tunnel(&proxy, &mut client, &target), srv);
    assert_eq!(res.unwrap(), b"");
}

#[test]
fn display_and_debug() {
    assert_eq!(v4().to_string(), "149.154.167.51:443");
    assert_eq!(TargetAddr::Domain("a.b".into(), 1).to_string(), "a.b:1");
    assert!(!format!("{:?}", creds()).contains("pass\""));
    let p = Proxy::Http {
        host: "h".into(),
        port: 3128,
        credentials: None,
    };
    assert_eq!(p.server(), ("h", 3128));
}
