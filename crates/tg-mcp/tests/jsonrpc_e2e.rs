//! End-to-end JSON-RPC over a byte stream, the path stdio uses.
//!
//! Each test pins the exact responses clients see for its requests.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use rmcp::model::ContentBlock;
use serde_json::{Value, json};
use tg_mcp::catalog::TOOLS_JSON;
use tg_mcp::transport::serve_io;
use tg_mcp::{
    Args, Catalog, ServerOptions, TelegramMcpServer, ToolContext, ToolError, ToolOutput,
    ToolRegistry,
};
use tokio::io::DuplexStream;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio_util::sync::CancellationToken;

struct Client {
    writer: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    next_id: i64,
    shutdown: CancellationToken,
}

impl Client {
    fn start(server: TelegramMcpServer<()>) -> Self {
        let (client_io, server_io) = tokio::io::duplex(1 << 22);
        let shutdown = CancellationToken::new();
        let (server_read, server_write) = tokio::io::split(server_io);
        tokio::spawn(serve_io(
            server,
            (server_read, server_write),
            shutdown.clone(),
        ));
        let (read, writer) = tokio::io::split(client_io);
        Self {
            writer,
            lines: BufReader::new(read).lines(),
            next_id: 0,
            shutdown,
        }
    }

    async fn send(&mut self, message: &Value) {
        let mut line = serde_json::to_string(message).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    /// Sends a request and returns the whole response message.
    async fn request(&mut self, method: &str, params: Option<Value>) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        self.send(&message).await;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
                .await
                .expect("response timed out")
                .unwrap()
                .expect("server closed the stream");
            let response: Value = serde_json::from_str(&line).unwrap();
            if response.get("id") == Some(&json!(id)) {
                return response;
            }
        }
    }

    async fn result(&mut self, method: &str, params: Option<Value>) -> Value {
        let response = self.request(method, params).await;
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("{method} failed: {response}"))
    }

    async fn initialize(&mut self) -> Value {
        let result = self
            .result(
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                })),
            )
            .await;
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        result
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.result(
            "tools/call",
            Some(json!({"name": name, "arguments": arguments})),
        )
        .await
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn no_aliases(_ctx: ToolContext<()>, _args: Args) -> Result<String, ToolError> {
    Ok("No aliases saved.".to_owned())
}

async fn slow(_ctx: ToolContext<()>, _args: Args) -> Result<String, ToolError> {
    tokio::time::sleep(Duration::from_secs(30)).await;
    Ok("too late".to_owned())
}

async fn explode(_ctx: ToolContext<()>, args: Args) -> Result<String, ToolError> {
    assert!(!args.is_null("account"), "handler bug");
    Err(ToolError::failed("flood wait"))
}

async fn refused(_ctx: ToolContext<()>, _args: Args) -> Result<ToolOutput, ToolError> {
    Ok(ToolOutput::Error(
        "Access to chat '7' is restricted by privacy policy.".to_owned(),
    ))
}

async fn photo(_ctx: ToolContext<()>, _args: Args) -> Result<Vec<ContentBlock>, ToolError> {
    Ok(vec![
        ContentBlock::text("Photo 1"),
        ContentBlock::image("aGVsbG8=", "image/jpeg"),
    ])
}

fn server(options: ServerOptions) -> TelegramMcpServer<()> {
    let mut registry = ToolRegistry::new();
    registry
        .register("list_contact_aliases", no_aliases)
        .unwrap()
        .register("get_me", slow)
        .unwrap()
        .register("get_drafts", explode)
        .unwrap()
        .register("open_photo", photo)
        .unwrap()
        .register("mark_as_read", refused)
        .unwrap();
    TelegramMcpServer::new(
        Catalog::embedded().unwrap(),
        registry,
        Arc::new(()),
        options,
    )
    .unwrap()
}

#[tokio::test]
async fn initialize_reports_identity_and_capabilities() {
    let full = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {
            "experimental": {},
            "prompts": {"listChanged": false},
            "resources": {"subscribe": false, "listChanged": false},
            "tools": {"listChanged": false},
            "extensions": {"io.modelcontextprotocol/events": {}}
        },
        "serverInfo": {"name": "telegram", "version": env!("CARGO_PKG_VERSION")}
    });

    let mut client = Client::start(server(ServerOptions {
        events_extension: true,
        ..ServerOptions::default()
    }));
    assert_eq!(client.initialize().await, full);

    // By default the events extension is not advertised until it exists.
    let mut expected = full.clone();
    expected["capabilities"]
        .as_object_mut()
        .unwrap()
        .remove("extensions");
    let mut client = Client::start(server(ServerOptions::default()));
    assert_eq!(client.initialize().await, expected);
}

#[tokio::test]
async fn listing_methods_return_expected_results() {
    let mut client = Client::start(server(ServerOptions::default()));
    client.initialize().await;

    let tools = client.result("tools/list", None).await;
    assert_eq!(
        tools.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["tools"],
        "no cursor or other fields for a 2025-06-18 client"
    );
    let published: Value = serde_json::from_str(TOOLS_JSON).unwrap();
    let listed = tools["tools"].as_array().unwrap();
    let expected = published["tools"].as_array().unwrap();
    assert_eq!(listed.len(), expected.len());
    for (actual, expected) in listed.iter().zip(expected) {
        assert_eq!(
            serde_json::to_string(actual).unwrap(),
            serde_json::to_string(expected).unwrap()
        );
    }

    assert_eq!(
        client.result("resources/list", None).await,
        json!({"resources": []})
    );
    assert_eq!(
        client.result("resources/templates/list", None).await,
        json!({"resourceTemplates": []})
    );
    assert_eq!(
        client.result("prompts/list", None).await,
        json!({"prompts": []})
    );
    assert_eq!(client.result("ping", None).await, json!({}));
}

#[tokio::test]
async fn tool_results_have_expected_shape() {
    let mut client = Client::start(server(ServerOptions::default()));
    client.initialize().await;

    assert_eq!(
        client.call("list_contact_aliases", json!({})).await,
        json!({
            "content": [{"type": "text", "text": "No aliases saved.", "annotations": {"audience": ["user"]}}],
            "structuredContent": {"result": "No aliases saved."},
            "isError": false
        })
    );

    assert_eq!(
        client.call("nope", json!({})).await,
        json!({
            "content": [{"type": "text", "text": "Unknown tool: nope", "annotations": {"audience": ["user"]}}],
            "isError": true
        })
    );

    assert_eq!(
        client.call("send_message", json!({"message": "hi"})).await,
        json!({
            "content": [{
                "type": "text",
                "text": "Error executing tool send_message: Invalid arguments for send_message:\n  chat_id: Field required",
                "annotations": {"audience": ["user"]}
            }],
            "isError": true
        })
    );

    // Arguments omitted entirely behave like an empty object.
    let response = client
        .result("tools/call", Some(json!({"name": "send_message"})))
        .await;
    assert!(
        response["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Error executing tool send_message: Invalid arguments for send_message:\n  chat_id: Field required\n  message: Field required")
    );
}

#[tokio::test]
async fn unimplemented_failing_and_panicking_tools_return_error_results() {
    let mut client = Client::start(server(ServerOptions::default()));
    client.initialize().await;

    let result = client
        .call("send_message", json!({"chat_id": 1, "message": "hi"}))
        .await;
    assert_eq!(result["isError"], json!(true));
    assert_eq!(
        result["content"][0]["text"],
        json!("Error executing tool send_message: this tool is not implemented in this build yet")
    );
    assert!(result.get("structuredContent").is_none());

    let result = client.call("get_drafts", json!({"account": "work"})).await;
    assert_eq!(result["isError"], json!(true));
    assert_eq!(
        result["content"][0]["text"],
        json!("Error executing tool get_drafts: flood wait")
    );

    let result = client.call("get_drafts", json!({})).await;
    assert_eq!(result["isError"], json!(true));
    assert_eq!(
        result["content"][0]["text"],
        json!("Error executing tool get_drafts: internal error: the tool handler panicked")
    );

    // A failure reply built by the handler keeps its text and is flagged as an error.
    let result = client.call("mark_as_read", json!({"chat_id": 7})).await;
    assert_eq!(result["isError"], json!(true));
    assert_eq!(
        result["content"][0]["text"],
        json!("Access to chat '7' is restricted by privacy policy.")
    );
    assert!(result.get("structuredContent").is_none());

    // The session survives a panicking handler.
    assert_eq!(client.result("ping", None).await, json!({}));
}

#[tokio::test]
async fn content_tools_return_blocks_without_structured_output() {
    let mut client = Client::start(server(ServerOptions::default()));
    client.initialize().await;

    let result = client.call("open_photo", json!({"chat_id": "me"})).await;
    assert_eq!(
        result,
        json!({
            "content": [
                {"type": "text", "text": "Photo 1", "annotations": {"audience": ["user"]}},
                {"type": "image", "data": "aGVsbG8=", "mimeType": "image/jpeg", "annotations": {"audience": ["user"]}}
            ],
            "isError": false
        })
    );
}

#[tokio::test]
async fn slow_tools_time_out_with_an_error_result() {
    let mut client = Client::start(server(ServerOptions {
        tool_timeout: Some(Duration::from_millis(50)),
        ..ServerOptions::default()
    }));
    client.initialize().await;

    let result = client.call("get_me", json!({})).await;
    assert_eq!(
        result,
        json!({
            "content": [{
                "type": "text",
                "text": "Telegram MCP tool timed out after 0.05s (code: GEN-TIMEOUT). Completion is unknown; a write may already have succeeded. Check destination state before retrying non-idempotent operations.",
                "annotations": {"audience": ["user"]}
            }],
            "isError": true
        })
    );
}

#[tokio::test]
async fn hidden_tools_look_unknown() {
    let mut client = Client::start(server(ServerOptions {
        exposed_tools: Some(["get_me".to_owned()].into()),
        ..ServerOptions::default()
    }));
    client.initialize().await;

    let tools = client.result("tools/list", None).await;
    assert_eq!(tools["tools"].as_array().unwrap().len(), 1);
    let result = client.call("list_contact_aliases", json!({})).await;
    assert_eq!(
        result["content"][0]["text"],
        json!("Unknown tool: list_contact_aliases")
    );
}
