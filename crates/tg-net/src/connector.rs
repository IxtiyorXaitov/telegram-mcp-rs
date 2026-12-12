//! Dialing: TCP (with timeout, `TCP_NODELAY`, optional keepalive and local bind), an optional
//! proxy hop, then the transport layers.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::net::{TcpSocket, TcpStream};

use crate::codec::{DEFAULT_MAX_FRAME_LEN, TransportKind};
use crate::connection::{Connection, StreamSetup};
use crate::dc::DcEndpoint;
use crate::error::NetError;
use crate::proxy::{Proxy, TargetAddr, http_connect, socks4_connect, socks5_connect};

/// Connection tuning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectOptions {
    /// Deadline for TCP connect plus proxy and fake-TLS handshakes.
    pub connect_timeout: Duration,
    /// Local address to bind before connecting.
    pub local_addr: Option<IpAddr>,
    /// TCP keepalive idle time, `None` to leave the OS default.
    pub keepalive: Option<Duration>,
    /// After sending the MTProxy header, wait this long for the proxy to hang up before handing
    /// the connection out. Not used for fake-TLS proxies, whose handshake
    /// already proves the proxy accepted us.
    pub mtproxy_probe: Option<Duration>,
    /// Largest accepted incoming payload.
    pub max_frame_len: usize,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            local_addr: None,
            keepalive: Some(Duration::from_secs(60)),
            mtproxy_probe: Some(Duration::from_secs(2)),
            max_frame_len: DEFAULT_MAX_FRAME_LEN,
        }
    }
}

/// Opens [`Connection`]s to data centers, directly or through a proxy.
#[derive(Debug, Clone, Default)]
pub struct Connector {
    proxy: Option<Proxy>,
    options: ConnectOptions,
}

impl Connector {
    /// A connector with default options.
    #[must_use]
    pub fn new(proxy: Option<Proxy>) -> Self {
        Self::with_options(proxy, ConnectOptions::default())
    }

    /// A connector with explicit options.
    #[must_use]
    pub fn with_options(proxy: Option<Proxy>, options: ConnectOptions) -> Self {
        Self { proxy, options }
    }

    /// The configured proxy.
    #[must_use]
    pub fn proxy(&self) -> Option<&Proxy> {
        self.proxy.as_ref()
    }

    /// The connection options.
    #[must_use]
    pub fn options(&self) -> &ConnectOptions {
        &self.options
    }

    /// Connects to `dc` with the requested codec.
    ///
    /// Direct and SOCKS/HTTP connections use `kind` as given; `obfuscated` adds obfuscated2
    /// (not possible with [`TransportKind::Full`]). Through an MTProxy the connection is always
    /// obfuscated and the codec is adjusted to what the secret allows
    /// (see [`MtProxySecret::transport_for`](crate::MtProxySecret::transport_for)).
    ///
    /// Not cancel-safe (a half-open connection is simply dropped). Everything up to the end of
    /// the handshakes runs under [`ConnectOptions::connect_timeout`].
    ///
    /// # Errors
    /// [`NetError`] for timeouts, resolution, proxy and handshake failures.
    pub async fn connect(
        &self,
        dc: &DcEndpoint,
        kind: TransportKind,
        obfuscated: bool,
    ) -> Result<Connection<TcpStream>, NetError> {
        let mut conn = tokio::time::timeout(
            self.options.connect_timeout,
            Box::pin(self.connect_inner(dc, kind, obfuscated)),
        )
        .await
        .map_err(|_| NetError::Timeout("connecting"))??;

        if let (Some(Proxy::MtProxy { secret, .. }), Some(wait)) =
            (&self.proxy, self.options.mtproxy_probe)
            && secret.fake_tls_domain().is_none()
        {
            conn.probe_eof(wait).await?;
        }
        tracing::debug!(dc = dc.dc_id, kind = ?conn.kind(), "transport connected");
        Ok(conn)
    }

    async fn connect_inner(
        &self,
        dc: &DcEndpoint,
        kind: TransportKind,
        obfuscated: bool,
    ) -> Result<Connection<TcpStream>, NetError> {
        let mut setup = if obfuscated {
            StreamSetup::obfuscated(kind, None)
        } else {
            StreamSetup::plain(kind)
        };
        setup.max_frame_len = self.options.max_frame_len;

        let Some(proxy) = &self.proxy else {
            let tcp = self.dial(dc.addr).await?;
            return Connection::establish(tcp, setup).await;
        };
        let (host, port) = proxy.server();
        let mut tcp = self.dial_host(host, port).await?;
        let leftover = match proxy {
            Proxy::MtProxy { secret, .. } => {
                let mut setup = StreamSetup::mtproxy(secret, kind, dc.dc_id);
                setup.max_frame_len = self.options.max_frame_len;
                return Connection::establish(tcp, setup).await;
            }
            _ => open_tunnel(proxy, &mut tcp, &TargetAddr::Ip(dc.addr)).await?,
        };
        Connection::establish_with(tcp, setup, &leftover).await
    }

    /// Resolves `host` and connects to the first address that accepts.
    async fn dial_host(&self, host: &str, port: u16) -> Result<TcpStream, NetError> {
        let addrs = tokio::net::lookup_host((host, port)).await?;
        let mut last_err = None;
        for addr in addrs {
            match self.dial(addr).await {
                Ok(s) => return Ok(s),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| NetError::Resolve(host.to_owned())))
    }

    async fn dial(&self, addr: SocketAddr) -> Result<TcpStream, NetError> {
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        if let Some(local) = self.options.local_addr {
            socket.bind(SocketAddr::new(local, 0))?;
        }
        let stream = socket.connect(addr).await?;
        stream.set_nodelay(true)?;
        if let Some(idle) = self.options.keepalive {
            let keepalive = socket2::TcpKeepalive::new().with_time(idle);
            socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive)?;
        }
        Ok(stream)
    }
}

/// Runs the SOCKS4/SOCKS5/HTTP handshake for `proxy` on `stream` towards `target` and returns
/// any bytes read past the handshake.
///
/// Host name targets are resolved locally first when the proxy is configured without remote DNS
/// (`rdns == false`). MTProxy needs no tunnel, so it returns immediately.
///
/// Not cancel-safe.
///
/// # Errors
/// Proxy handshake and resolution errors.
pub async fn open_tunnel<S>(
    proxy: &Proxy,
    stream: &mut S,
    target: &TargetAddr,
) -> Result<Vec<u8>, NetError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + ?Sized,
{
    match proxy {
        Proxy::Socks5 {
            credentials, rdns, ..
        } => {
            let target = resolve_unless(*rdns, target, false).await?;
            socks5_connect(stream, &target, credentials.as_ref()).await?;
            Ok(Vec::new())
        }
        Proxy::Socks4 { user_id, rdns, .. } => {
            let target = resolve_unless(*rdns, target, true).await?;
            socks4_connect(stream, &target, user_id.as_deref()).await?;
            Ok(Vec::new())
        }
        Proxy::Http { credentials, .. } => {
            Ok(http_connect(stream, target, credentials.as_ref()).await?)
        }
        Proxy::MtProxy { .. } => Ok(Vec::new()),
    }
}

/// With `rdns == false`, turns a host name target into an IP target (IPv4 only for SOCKS4).
async fn resolve_unless(
    rdns: bool,
    target: &TargetAddr,
    ipv4_only: bool,
) -> Result<TargetAddr, NetError> {
    match target {
        TargetAddr::Domain(host, port) if !rdns => {
            let mut addrs = tokio::net::lookup_host((host.as_str(), *port)).await?;
            addrs
                .find(|a| !ipv4_only || a.is_ipv4())
                .map(TargetAddr::Ip)
                .ok_or_else(|| NetError::Resolve(host.clone()))
        }
        _ => Ok(target.clone()),
    }
}
