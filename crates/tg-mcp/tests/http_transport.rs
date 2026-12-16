//! Streamable HTTP transport: stateless, SSE-framed, Host/Origin checked.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tg_mcp::transport::http_router;
use tg_mcp::{Catalog, HttpOptions, ServerOptions, Settings, TelegramMcpServer, ToolRegistry};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

fn router(env: &[(&str, &str)]) -> axum::Router {
    let env: std::collections::HashMap<String, String> = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let settings = Settings::from_sources(&[], |k| env.get(k).cloned()).unwrap();
    let server = TelegramMcpServer::new(
        Catalog::embedded().unwrap(),
        ToolRegistry::<()>::new(),
        Arc::new(()),
        ServerOptions::default(),
    )
    .unwrap();
    http_router(
        server,
        &HttpOptions::from_settings(&settings),
        &CancellationToken::new(),
    )
}

fn post(body: &Value, host: &str, origin: Option<&str>) -> Request<Body> {
    let mut builder = Request::post("/mcp")
        .header("host", host)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18");
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

/// Extracts the JSON-RPC messages from an SSE (or plain JSON) body.
async fn messages(response: axum::response::Response) -> Vec<Value> {
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 24)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        return vec![value];
    }
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str(data.trim()).ok())
        .collect()
}

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }
    })
}

#[tokio::test]
async fn initialize_over_http_is_stateless() {
    let response = router(&[])
        .oneshot(post(&initialize(), "127.0.0.1:8765", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("mcp-session-id").is_none());
    let messages = messages(response).await;
    let result = &messages.last().unwrap()["result"];
    assert_eq!(
        result["serverInfo"],
        json!({"name": "telegram", "version": env!("CARGO_PKG_VERSION")})
    );
    assert_eq!(result["protocolVersion"], json!("2025-06-18"));
}

#[tokio::test]
async fn tool_calls_work_without_a_session() {
    let call = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {"name": "nope", "arguments": {}}
    });
    let response = router(&[])
        .oneshot(post(&call, "localhost:8765", Some("http://localhost:3000")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let messages = messages(response).await;
    assert_eq!(
        messages.last().unwrap()["result"],
        json!({
            "content": [{"type": "text", "text": "Unknown tool: nope", "annotations": {"audience": ["user"]}}],
            "isError": true
        })
    );
}

#[tokio::test]
async fn foreign_hosts_and_origins_are_rejected() {
    let response = router(&[])
        .oneshot(post(&initialize(), "evil.example:8765", None))
        .await
        .unwrap();
    assert!(response.status().is_client_error(), "{}", response.status());

    let response = router(&[])
        .oneshot(post(
            &initialize(),
            "127.0.0.1:8765",
            Some("https://evil.example"),
        ))
        .await
        .unwrap();
    assert!(response.status().is_client_error(), "{}", response.status());

    // Custom hosts without custom origins refuse every browser origin.
    let custom = [("MCP_ALLOWED_HOSTS", "mcp.example:*")];
    let response = router(&custom)
        .oneshot(post(&initialize(), "mcp.example:443", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = router(&custom)
        .oneshot(post(
            &initialize(),
            "mcp.example:443",
            Some("https://mcp.example"),
        ))
        .await
        .unwrap();
    assert!(response.status().is_client_error(), "{}", response.status());
}
