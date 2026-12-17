//! [`Network`] over real TCP connections (`tg-net`).

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use tg_mtproto::handshake::inner_data_dc_id;
use tg_mtsender::{Connect, Frame, FrameRead, FrameWrite};
use tg_net::{
    ConnectionReader, ConnectionWriter, Connector, DcEndpoint, DcEnvironment, TransportKind,
};
use tl_api::types;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use crate::client::Network;

/// Connections to Telegram over TCP, optionally through a proxy.
#[derive(Debug)]
pub struct TcpNetwork {
    connector: Arc<Connector>,
    env: DcEnvironment,
    ipv6: bool,
    kind: TransportKind,
    obfuscated: bool,
    /// Addresses learned from `help.getConfig`.
    known: RwLock<HashMap<i32, SocketAddr>>,
    /// Scripted server used instead of TCP (tests only).
    #[cfg(any(test, feature = "testkit"))]
    mock: Option<crate::testkit::MockTelegram>,
}

impl TcpNetwork {
    /// A network for production or test servers. The default transport is obfuscated
    /// intermediate, which passes most middleboxes.
    #[must_use]
    pub fn new(connector: Connector, env: DcEnvironment, ipv6: bool) -> Self {
        Self {
            connector: Arc::new(connector),
            env,
            ipv6,
            kind: TransportKind::Intermediate,
            obfuscated: true,
            known: RwLock::new(HashMap::new()),
            #[cfg(any(test, feature = "testkit"))]
            mock: None,
        }
    }

    /// A network whose every DC is the scripted server `mock`.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn mock(mock: crate::testkit::MockTelegram) -> Self {
        let mut net = Self::new(Connector::new(None), DcEnvironment::Test, false);
        net.mock = Some(mock);
        net
    }

    /// Uses a specific framing, with or without obfuscation.
    #[must_use]
    pub const fn with_transport(mut self, kind: TransportKind, obfuscated: bool) -> Self {
        self.kind = kind;
        self.obfuscated = obfuscated;
        self
    }

    fn endpoint(&self, dc_id: i32) -> Option<DcEndpoint> {
        let header = tg_net::dc::header_dc_id(dc_id, self.env, false)?;
        let known = self
            .known
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(addr) = known.get(&dc_id) {
            return Some(DcEndpoint {
                dc_id: header,
                addr: *addr,
            });
        }
        drop(known);
        DcEndpoint::bootstrap(u8::try_from(dc_id).ok()?, self.env, self.ipv6)
    }
}

impl Network for TcpNetwork {
    type Conn = TcpDc;

    fn connector(&self, dc_id: i32) -> TcpDc {
        TcpDc {
            connector: Arc::clone(&self.connector),
            endpoint: self.endpoint(dc_id),
            dc_id,
            kind: self.kind,
            obfuscated: self.obfuscated,
            #[cfg(any(test, feature = "testkit"))]
            mock: self.mock.clone(),
        }
    }

    fn handshake_dc(&self, dc_id: i32) -> i32 {
        inner_data_dc_id(dc_id, self.env == DcEnvironment::Test, false)
    }

    fn update_dc_options(&self, options: &[types::DcOption]) {
        let mut best: HashMap<i32, (u8, SocketAddr)> = HashMap::new();
        for o in options {
            if o.media_only || o.cdn || o.tcpo_only || o.ipv6 != self.ipv6 {
                continue;
            }
            let Ok(ip) = o.ip_address.parse() else {
                continue;
            };
            let Ok(port) = u16::try_from(o.port) else {
                continue;
            };
            // Prefer static addresses, then the first one listed.
            let rank = u8::from(!o.r#static);
            let addr = SocketAddr::new(ip, port);
            best.entry(o.id)
                .and_modify(|e| {
                    if rank < e.0 {
                        *e = (rank, addr);
                    }
                })
                .or_insert((rank, addr));
        }
        let mut known = self
            .known
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (dc, (_, addr)) in best {
            known.insert(dc, addr);
        }
    }
}

/// Opens connections to one DC.
#[derive(Debug, Clone)]
pub struct TcpDc {
    connector: Arc<Connector>,
    endpoint: Option<DcEndpoint>,
    dc_id: i32,
    kind: TransportKind,
    obfuscated: bool,
    #[cfg(any(test, feature = "testkit"))]
    mock: Option<crate::testkit::MockTelegram>,
}

/// Receiving half of a TCP connection.
#[derive(Debug)]
pub struct TcpReader(Reader);

// The mock variant only exists in test builds.
#[cfg_attr(any(test, feature = "testkit"), allow(clippy::large_enum_variant))]
#[derive(Debug)]
enum Reader {
    Tcp(ConnectionReader<OwnedReadHalf>),
    #[cfg(any(test, feature = "testkit"))]
    Mock(crate::testkit::MockRead),
}

/// Sending half of a TCP connection.
#[derive(Debug)]
pub struct TcpWriter(Writer);

// The mock variant only exists in test builds.
#[cfg_attr(any(test, feature = "testkit"), allow(clippy::large_enum_variant))]
#[derive(Debug)]
enum Writer {
    Tcp(ConnectionWriter<OwnedWriteHalf>),
    #[cfg(any(test, feature = "testkit"))]
    Mock(crate::testkit::MockWrite),
}

impl Connect for TcpDc {
    type Read = TcpReader;
    type Write = TcpWriter;

    async fn connect(&self) -> io::Result<(TcpReader, TcpWriter)> {
        #[cfg(any(test, feature = "testkit"))]
        if let Some(mock) = &self.mock {
            let (r, w) = mock.open();
            return Ok((TcpReader(Reader::Mock(r)), TcpWriter(Writer::Mock(w))));
        }
        let endpoint = self.endpoint.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no address for DC {}", self.dc_id),
            )
        })?;
        let conn = self
            .connector
            .connect(&endpoint, self.kind, self.obfuscated)
            .await
            .map_err(io::Error::other)?;
        let (r, w) = conn.into_tcp_split();
        Ok((TcpReader(Reader::Tcp(r)), TcpWriter(Writer::Tcp(w))))
    }
}

impl FrameRead for TcpReader {
    async fn recv(&mut self) -> io::Result<Frame> {
        // Infallible unless the test variant is built in.
        #[allow(clippy::infallible_destructuring_match)]
        let reader = match &mut self.0 {
            Reader::Tcp(r) => r,
            #[cfg(any(test, feature = "testkit"))]
            Reader::Mock(r) => return r.recv().await,
        };
        match reader.recv().await.map_err(io::Error::other)? {
            tg_net::Frame::Payload(b) => Ok(Frame::Packet(b.to_vec())),
            tg_net::Frame::Status(code) => Ok(Frame::Status(code)),
        }
    }
}

impl FrameWrite for TcpWriter {
    async fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        #[allow(clippy::infallible_destructuring_match)]
        let writer = match &mut self.0 {
            Writer::Tcp(w) => w,
            #[cfg(any(test, feature = "testkit"))]
            Writer::Mock(w) => return w.send(packet).await,
        };
        writer.send(packet).await.map_err(io::Error::other)?;
        writer.flush().await.map_err(io::Error::other)
    }
}
