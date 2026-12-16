//! Request checks in front of the Streamable HTTP transport, outer to inner:
//!
//! 1. [`negotiate`] on every route: `Origin` validation (403 `Invalid Origin
//!    header`), then, except on the signed `/media/` and `/upload/` routes,
//!    `MCP-Protocol-Version` negotiation: duplicate or unsupported versions are
//!    refused with a JSON-RPC 400, `OPTIONS` is answered as a CORS preflight,
//!    a plain `GET /mcp` probe gets a discovery document when no bearer token
//!    is configured, and every other response gets `mcp-protocol-version` and
//!    `access-control-expose-headers` added when missing.
//! 2. [`guard_mcp`] on `/mcp` only: bearer authentication when
//!    `TELEGRAM_MCP_HTTP_TOKEN` is set (401), then a POST `Content-Type`
//!    that is not `application/json` (400 `Invalid Content-Type header`),
//!    then `Host` validation (421 `Invalid Host header`).
//!
//! Header values are compared as raw bytes, so non-ASCII bytes are matched
//! exactly rather than decoded.

use std::fmt;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;
use subtle::ConstantTimeEq as _;

/// Protocol versions accepted in the `MCP-Protocol-Version` header.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
    "2026-07-28",
];
/// Version assumed when a request carries no `MCP-Protocol-Version` header.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";
/// Newest supported protocol version.
pub const LATEST_PROTOCOL_VERSION: &str = "2026-07-28";

/// Name of the protocol version header (lowercase, as sent on responses).
pub const MCP_PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";

const MCP_PATH: &str = "/mcp";
const MEDIA_ROUTE_PREFIX: &str = "/media/";
const UPLOAD_ROUTE_PREFIX: &str = "/upload/";

const TOKEN_ERROR: &str =
    "TELEGRAM_MCP_HTTP_TOKEN must contain at least 32 printable ASCII characters";
const UNAUTHORIZED_BODY: &str =
    r#"{"error": "invalid_token", "error_description": "Authentication required"}"#;
const WWW_AUTHENTICATE: &str =
    r#"Bearer error="invalid_token", error_description="Authentication required""#;
const ALLOWED_METHODS: &str = "GET, POST, DELETE, OPTIONS, HEAD";
const PREFLIGHT_ALLOW_HEADERS: &str = "Content-Type, Accept, MCP-Protocol-Version, \
     MCP-Session-Id, Authorization, Mcp-Method, Mcp-Name";
const EXPOSE_HEADERS: &str = "MCP-Protocol-Version, MCP-Session-Id";
const DEFAULT_EXPOSE_HEADERS: &str = "*, mcp-protocol-version, mcp-session-id";
const SERVER_NAME: &str = "telegram";

/// The static bearer token from `TELEGRAM_MCP_HTTP_TOKEN`.
///
/// `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpToken(String);

impl HttpToken {
    /// Validates a configured token: at least 32 characters, each printable
    /// ASCII (`!` to `~`).
    ///
    /// # Errors
    ///
    /// Returns the startup error message.
    pub fn new(token: &str) -> Result<Self, String> {
        let printable = token.chars().all(|c| matches!(c, '!'..='~'));
        if token.chars().count() < 32 || !printable {
            return Err(TOKEN_ERROR.to_owned());
        }
        Ok(Self(token.to_owned()))
    }

    /// Opaque owner identity derived from the token, used to own webhook
    /// subscriptions: `telegram-mcp-owner-` followed by the hex
    /// HMAC-SHA256 of `telegram-mcp/webhook-owner/v1` keyed with the token.
    #[must_use]
    pub fn principal(&self) -> String {
        use std::fmt::Write as _;
        let mut principal = String::from("telegram-mcp-owner-");
        if let Ok(mut mac) = <Hmac<Sha256> as KeyInit>::new_from_slice(self.0.as_bytes()) {
            mac.update(b"telegram-mcp/webhook-owner/v1");
            for byte in mac.finalize().into_bytes() {
                let _ = write!(principal, "{byte:02x}");
            }
        }
        principal
    }

    /// Compares a presented token in constant time (for equal lengths).
    #[must_use]
    pub fn matches(&self, presented: &[u8]) -> bool {
        bool::from(self.0.as_bytes().ct_eq(presented))
    }
}

impl fmt::Debug for HttpToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HttpToken(..)")
    }
}

/// State for [`negotiate`].
#[derive(Debug, Clone)]
pub struct NegotiationConfig {
    /// Accepted browser origins; `scheme://host:*` means any port 1..=65535.
    pub allowed_origins: Vec<String>,
    /// Whether bearer authentication is configured (disables the discovery probe).
    pub authenticated: bool,
    /// The version the discovery probe reports (the server's own).
    pub server_version: String,
}

/// State for [`guard_mcp`].
#[derive(Debug, Clone)]
pub struct GuardConfig {
    /// Required bearer token, if any.
    pub token: Option<HttpToken>,
    /// Accepted `Host` values; `host:*` means `host:` followed by anything.
    pub allowed_hosts: Vec<String>,
}

/// Exact match, or `scheme://host:*` with a numeric port in 1..=65535.
#[must_use]
pub fn origin_allowed(origin: &[u8], allowed_origins: &[String]) -> bool {
    allowed_origins.iter().any(|allowed| {
        if origin == allowed.as_bytes() {
            return true;
        }
        let Some(base) = allowed.strip_suffix('*') else {
            return false;
        };
        if !base.ends_with(':') {
            return false;
        }
        origin.strip_prefix(base.as_bytes()).is_some_and(valid_port)
    })
}

fn valid_port(port: &[u8]) -> bool {
    if port.is_empty() || !port.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let significant = port
        .iter()
        .position(|&b| b != b'0')
        .and_then(|start| port.get(start..))
        .unwrap_or_default();
    if significant.len() > 5 {
        return false;
    }
    let value = significant
        .iter()
        .fold(0_u32, |acc, &b| acc * 10 + u32::from(b - b'0'));
    (1..=65_535).contains(&value)
}

/// Exact match, or `host:*` matching any value that starts with `host:`.
#[must_use]
pub fn host_allowed(host: &[u8], allowed_hosts: &[String]) -> bool {
    allowed_hosts.iter().any(|allowed| {
        host == allowed.as_bytes()
            || allowed.strip_suffix(":*").is_some_and(|base| {
                host.strip_prefix(base.as_bytes())
                    .is_some_and(|rest| rest.starts_with(b":"))
            })
    })
}

fn trim(bytes: &[u8]) -> &[u8] {
    bytes.trim_ascii()
}

fn text_response(status: StatusCode, text: &'static str) -> Response {
    let mut response = Response::new(Body::from(text));
    *response.status_mut() = status;
    response
}

fn json_response(status: StatusCode, body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn jsonrpc_bad_request(message: &str) -> Response {
    let message = serde_json::to_string(message).unwrap_or_else(|_| "\"\"".to_owned());
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":"server-error","error":{{"code":-32600,"message":{message}}}}}"#
    );
    let mut response = json_response(StatusCode::BAD_REQUEST, body);
    response.headers_mut().insert(
        MCP_PROTOCOL_VERSION_HEADER,
        HeaderValue::from_static(DEFAULT_PROTOCOL_VERSION),
    );
    response
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn insert_cors_origin(headers: &mut HeaderMap, origin: Option<&HeaderValue>) {
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
}

/// Origin validation and protocol negotiation for every HTTP route.
pub async fn negotiate(
    State(config): State<Arc<NegotiationConfig>>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin = match (origins.next(), origins.next()) {
        (Some(_), Some(_)) => {
            tracing::warn!("Rejected request with duplicate Origin headers");
            return text_response(StatusCode::FORBIDDEN, "Invalid Origin header");
        }
        (Some(value), None) => {
            let trimmed = trim(value.as_bytes());
            if trimmed.is_empty() || !origin_allowed(trimmed, &config.allowed_origins) {
                tracing::warn!(
                    "Rejected request from disallowed Origin: {}",
                    latin1(trimmed)
                );
                return text_response(StatusCode::FORBIDDEN, "Invalid Origin header");
            }
            HeaderValue::from_bytes(trimmed).ok()
        }
        _ => None,
    };

    let path = request.uri().path();
    if path.starts_with(MEDIA_ROUTE_PREFIX) || path.starts_with(UPLOAD_ROUTE_PREFIX) {
        return next.run(request).await;
    }

    let mut versions = headers.get_all(MCP_PROTOCOL_VERSION_HEADER).iter();
    let requested = match (versions.next(), versions.next()) {
        (Some(_), Some(_)) => {
            return jsonrpc_bad_request("Bad Request: Duplicate MCP-Protocol-Version header");
        }
        (Some(value), None) => Some(trim(value.as_bytes())).filter(|v| !v.is_empty()),
        _ => None,
    };

    if request.method() == Method::OPTIONS {
        return preflight(requested, origin.as_ref());
    }

    let negotiated = match requested {
        None => DEFAULT_PROTOCOL_VERSION,
        Some(version) => {
            match SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|v| v.as_bytes() == version)
            {
                Some(v) => v,
                None => {
                    return jsonrpc_bad_request(&format!(
                        "Bad Request: Unsupported protocol version: {}. Supported versions: {}",
                        latin1(version),
                        SUPPORTED_PROTOCOL_VERSIONS.join(", ")
                    ));
                }
            }
        }
    };

    let accepts_stream = headers.get_all(header::ACCEPT).iter().any(|v| {
        latin1(v.as_bytes())
            .to_lowercase()
            .contains("text/event-stream")
    });
    if request.method() == Method::GET
        && !accepts_stream
        && path.trim_end_matches('/') == MCP_PATH
        && !config.authenticated
    {
        return discovery(negotiated, &config.server_version, origin.as_ref());
    }

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if !headers.contains_key(MCP_PROTOCOL_VERSION_HEADER) {
        headers.insert(
            MCP_PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static(negotiated),
        );
    }
    if !headers.contains_key(header::ACCESS_CONTROL_EXPOSE_HEADERS) {
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(DEFAULT_EXPOSE_HEADERS),
        );
    }
    response
}

fn preflight(requested: Option<&[u8]>, origin: Option<&HeaderValue>) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    let headers = response.headers_mut();
    headers.insert(header::ALLOW, HeaderValue::from_static(ALLOWED_METHODS));
    let version = requested
        .and_then(|v| HeaderValue::from_bytes(v).ok())
        .unwrap_or_else(|| HeaderValue::from_static(LATEST_PROTOCOL_VERSION));
    headers.insert(MCP_PROTOCOL_VERSION_HEADER, version);
    insert_cors_origin(headers, origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(ALLOWED_METHODS),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(PREFLIGHT_ALLOW_HEADERS),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
    response
}

fn discovery(negotiated: &'static str, version: &str, origin: Option<&HeaderValue>) -> Response {
    let versions = SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .map(|v| format!("\"{v}\""))
        .collect::<Vec<_>>()
        .join(",");
    let body = format!(
        r#"{{"name":"{SERVER_NAME}","version":"{version}","protocolVersions":[{versions}],"latestProtocolVersion":"{LATEST_PROTOCOL_VERSION}","negotiatedProtocolVersion":"{negotiated}"}}"#
    );
    let mut response = json_response(StatusCode::OK, body);
    let headers = response.headers_mut();
    headers.insert(
        MCP_PROTOCOL_VERSION_HEADER,
        HeaderValue::from_static(negotiated),
    );
    insert_cors_origin(headers, origin);
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
    response
}

fn unauthorized() -> Response {
    let mut response = json_response(StatusCode::UNAUTHORIZED, UNAUTHORIZED_BODY.to_owned());
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(WWW_AUTHENTICATE),
    );
    response
}

fn bearer_ok(headers: &HeaderMap, token: &HttpToken) -> bool {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let bytes = value.as_bytes();
    match (bytes.get(..7), bytes.get(7..)) {
        (Some(scheme), Some(presented)) if scheme.eq_ignore_ascii_case(b"bearer ") => {
            token.matches(presented)
        }
        _ => false,
    }
}

/// Bearer authentication and `Host` validation for the `/mcp` route.
pub async fn guard_mcp(
    State(config): State<Arc<GuardConfig>>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    if let Some(token) = &config.token
        && !bearer_ok(headers, token)
    {
        return unauthorized();
    }
    if request.method() == Method::POST {
        let json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.as_bytes().get(..16))
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"application/json"));
        if !json {
            tracing::warn!("Invalid Content-Type header in POST request");
            return text_response(StatusCode::BAD_REQUEST, "Invalid Content-Type header");
        }
    }
    let host = headers
        .get(header::HOST)
        .map_or(&[][..], HeaderValue::as_bytes);
    if host.is_empty() {
        tracing::warn!("Missing Host header in request");
        return text_response(StatusCode::MISDIRECTED_REQUEST, "Invalid Host header");
    }
    if !host_allowed(host, &config.allowed_hosts) {
        tracing::warn!("Invalid Host header: {}", latin1(host));
        return text_response(StatusCode::MISDIRECTED_REQUEST, "Invalid Host header");
    }
    next.run(request).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt as _;

    use super::*;
    use crate::transport::{HttpOptions, http_router_with_routes};
    use crate::{Catalog, ServerOptions, Settings, TelegramMcpServer, ToolRegistry};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const PRINCIPAL_HEX: &str = "543efb042f90af1cb8e7a0b27eab427b646ab0b424ef14750f4f459577380ba5";
    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;

    fn router(env: &[(&str, &str)]) -> axum::Router {
        let env: std::collections::HashMap<String, String> = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let args = ["--transport".to_owned(), "http".to_owned()];
        let settings = Settings::from_sources(&args, |k| env.get(k).cloned()).unwrap();
        let server = TelegramMcpServer::new(
            Catalog::embedded().unwrap(),
            ToolRegistry::<()>::new(),
            Arc::new(()),
            ServerOptions::default(),
        )
        .unwrap();
        let media =
            axum::Router::new().route("/media/{token}", axum::routing::get(|| async { "media" }));
        http_router_with_routes(
            server,
            &HttpOptions::from_settings(&settings),
            media,
            &CancellationToken::new(),
        )
    }

    fn authed() -> axum::Router {
        router(&[("TELEGRAM_MCP_HTTP_TOKEN", TOKEN)])
    }

    fn post(host: &str) -> axum::http::request::Builder {
        Request::post("/mcp")
            .header("host", host)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
    }

    async fn send(router: axum::Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|v| v.to_str().ok())
    }

    #[test]
    fn origin_patterns() {
        let allowed = [
            "http://localhost:*".to_owned(),
            "https://app.example".to_owned(),
        ];
        assert!(origin_allowed(b"https://app.example", &allowed));
        assert!(origin_allowed(b"http://localhost:3000", &allowed));
        assert!(origin_allowed(b"http://localhost:065535", &allowed));
        assert!(!origin_allowed(b"http://localhost", &allowed));
        assert!(!origin_allowed(b"http://localhost:", &allowed));
        assert!(!origin_allowed(b"http://localhost:0", &allowed));
        assert!(!origin_allowed(b"http://localhost:65536", &allowed));
        assert!(!origin_allowed(
            b"http://localhost:99999999999999999999",
            &allowed
        ));
        assert!(!origin_allowed(b"http://localhost:80.evil", &allowed));
        assert!(!origin_allowed(b"https://app.example:443", &allowed));
        assert!(!origin_allowed(b"http://localhost:1", &[]));
    }

    #[test]
    fn host_patterns() {
        let allowed = ["localhost:*".to_owned(), "mcp.example".to_owned()];
        assert!(host_allowed(b"localhost:8765", &allowed));
        assert!(host_allowed(b"localhost:anything", &allowed));
        assert!(host_allowed(b"mcp.example", &allowed));
        assert!(!host_allowed(b"localhost", &allowed));
        assert!(!host_allowed(b"localhost.evil:80", &allowed));
        assert!(!host_allowed(b"mcp.example:443", &allowed));
    }

    #[test]
    fn token_debug_is_redacted() {
        let token = HttpToken::new(TOKEN).unwrap();
        assert_eq!(format!("{token:?}"), "HttpToken(..)");
        assert!(!token.matches(b"0123456789abcdef0123456789abcde"));
        // Hex HMAC-SHA256 of "telegram-mcp/webhook-owner/v1" keyed with TOKEN.
        assert_eq!(
            token.principal(),
            format!("telegram-mcp-owner-{PRINCIPAL_HEX}")
        );
    }

    #[tokio::test]
    async fn missing_or_wrong_token_is_401() {
        for auth in [None, Some("Bearer nope"), Some("Basic abc"), Some("Bearer")] {
            let mut request = post("127.0.0.1:8765");
            if let Some(auth) = auth {
                request = request.header("authorization", auth);
            }
            let (status, headers, body) =
                send(authed(), request.body(Body::from(INIT)).unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(
                body,
                r#"{"error": "invalid_token", "error_description": "Authentication required"}"#
            );
            assert_eq!(
                header_str(&headers, "www-authenticate"),
                Some(
                    r#"Bearer error="invalid_token", error_description="Authentication required""#
                )
            );
            assert_eq!(
                header_str(&headers, "content-type"),
                Some("application/json")
            );
            assert_eq!(
                header_str(&headers, "mcp-protocol-version"),
                Some("2025-11-25")
            );
        }
    }

    #[tokio::test]
    async fn valid_token_reaches_mcp() {
        for scheme in ["Bearer", "bearer", "BEARER"] {
            let request = post("127.0.0.1:8765")
                .header("authorization", format!("{scheme} {TOKEN}"))
                .body(Body::from(INIT))
                .unwrap();
            let (status, _, body) = send(authed(), request).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(body.contains("\"serverInfo\""), "{body}");
        }
    }

    #[tokio::test]
    async fn auth_runs_before_host_check() {
        let request = post("evil.example").body(Body::from(INIT)).unwrap();
        let (status, _, _) = send(authed(), request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let request = post("evil.example")
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::from(INIT))
            .unwrap();
        let (status, _, body) = send(authed(), request).await;
        assert_eq!(status, StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(body, "Invalid Host header");
    }

    #[tokio::test]
    async fn media_routes_skip_auth_and_host_but_not_origin() {
        let request = Request::get("/media/abc")
            .header("host", "evil.example")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = send(authed(), request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "media");
        assert!(!headers.contains_key("mcp-protocol-version"));
        let request = Request::get("/media/abc")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = send(authed(), request).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, "Invalid Origin header");
    }

    #[tokio::test]
    async fn post_content_type_check_precedes_host_check() {
        for content_type in [None, Some("text/plain"), Some("application/jso")] {
            let mut request = Request::post("/mcp").header("host", "evil.example");
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let (status, _, body) =
                send(router(&[]), request.body(Body::from(INIT)).unwrap()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{content_type:?}");
            assert_eq!(body, "Invalid Content-Type header");
        }
        let request = Request::post("/mcp")
            .header("host", "localhost:1")
            .header("content-type", "Application/JSON; charset=utf-8")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(INIT))
            .unwrap();
        assert_eq!(send(router(&[]), request).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn host_check() {
        for host in ["evil.example:8765", "localhost", "127.0.0.1"] {
            let request = post(host).body(Body::from(INIT)).unwrap();
            let (status, headers, body) = send(router(&[]), request).await;
            assert_eq!(status, StatusCode::MISDIRECTED_REQUEST, "{host}");
            assert_eq!(body, "Invalid Host header");
            assert!(!headers.contains_key("content-type"));
        }
        let request = post("[::1]:1").body(Body::from(INIT)).unwrap();
        assert_eq!(send(router(&[]), request).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn origin_check() {
        let rejected = [
            vec!["https://evil.example"],
            vec!["http://localhost:0"],
            vec!["http://localhost:3000", "http://localhost:3000"],
            vec![" "],
        ];
        for origins in rejected {
            let mut request = post("localhost:8765");
            for origin in &origins {
                request = request.header("origin", *origin);
            }
            let (status, headers, body) =
                send(router(&[]), request.body(Body::from(INIT)).unwrap()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{origins:?}");
            assert_eq!(body, "Invalid Origin header");
            assert!(!headers.contains_key("content-type"));
        }
        let request = post("localhost:8765")
            .header("origin", "http://localhost:3000")
            .body(Body::from(INIT))
            .unwrap();
        assert_eq!(send(router(&[]), request).await.0, StatusCode::OK);
        // Custom hosts without custom origins refuse every browser origin.
        let custom = router(&[("MCP_ALLOWED_HOSTS", "mcp.example")]);
        let request = post("mcp.example")
            .header("origin", "http://localhost:3000")
            .body(Body::from(INIT))
            .unwrap();
        assert_eq!(send(custom, request).await.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn protocol_version_errors() {
        let request = post("localhost:1")
            .header("mcp-protocol-version", "1999-01-01")
            .body(Body::from(INIT))
            .unwrap();
        let (status, headers, body) = send(router(&[]), request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":"server-error","error":{"code":-32600,"message":"Bad Request: Unsupported protocol version: 1999-01-01. Supported versions: 2024-11-05, 2025-03-26, 2025-06-18, 2025-11-25, 2026-07-28"}}"#
        );
        assert_eq!(
            header_str(&headers, "mcp-protocol-version"),
            Some("2025-11-25")
        );
        let request = post("localhost:1")
            .header("mcp-protocol-version", "2025-06-18")
            .header("mcp-protocol-version", "2025-06-18")
            .body(Body::from(INIT))
            .unwrap();
        let (status, _, body) = send(router(&[]), request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":"server-error","error":{"code":-32600,"message":"Bad Request: Duplicate MCP-Protocol-Version header"}}"#
        );
    }

    #[tokio::test]
    async fn preflight_needs_no_token() {
        for path in ["/mcp", "/elsewhere"] {
            let request = Request::options(path)
                .header("origin", "http://127.0.0.1:5173")
                .body(Body::empty())
                .unwrap();
            let (status, headers, body) = send(authed(), request).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{path}");
            assert_eq!(body, "");
            assert_eq!(header_str(&headers, "allow"), Some(ALLOWED_METHODS));
            assert_eq!(
                header_str(&headers, "mcp-protocol-version"),
                Some("2026-07-28")
            );
            assert_eq!(
                header_str(&headers, "access-control-allow-origin"),
                Some("http://127.0.0.1:5173")
            );
            assert_eq!(header_str(&headers, "vary"), Some("Origin"));
            assert_eq!(
                header_str(&headers, "access-control-allow-headers"),
                Some(PREFLIGHT_ALLOW_HEADERS)
            );
        }
    }

    #[tokio::test]
    async fn discovery_probe_only_without_token() {
        let probe = |path: &str| {
            Request::get(path)
                .header("host", "localhost:1")
                .header("mcp-protocol-version", "2025-06-18")
                .body(Body::empty())
                .unwrap()
        };
        let (status, headers, body) = send(router(&[]), probe("/mcp/")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            format!(
                r#"{{"name":"telegram","version":"{}","protocolVersions":["2024-11-05","2025-03-26","2025-06-18","2025-11-25","2026-07-28"],"latestProtocolVersion":"2026-07-28","negotiatedProtocolVersion":"2025-06-18"}}"#,
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_eq!(
            header_str(&headers, "mcp-protocol-version"),
            Some("2025-06-18")
        );
        let (status, _, _) = send(authed(), probe("/mcp")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn forwarded_responses_get_negotiation_headers() {
        let request = post("localhost:1").body(Body::from(INIT)).unwrap();
        let (status, headers, _) = send(router(&[]), request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_str(&headers, "mcp-protocol-version"),
            Some("2025-11-25")
        );
        assert_eq!(
            header_str(&headers, "access-control-expose-headers"),
            Some(DEFAULT_EXPOSE_HEADERS)
        );
    }
}
