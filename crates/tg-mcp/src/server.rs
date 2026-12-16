//! The MCP server: identity, `tools/list` and the `tools/call` pipeline.
//!
//! `tools/call` runs these steps:
//!
//! 1. unknown (or hidden) tool: `Unknown tool: <name>`;
//! 2. argument validation (see [`crate::validate`]);
//! 3. the handler, under `TELEGRAM_TOOL_TIMEOUT_SECONDS` (default 55 s);
//! 4. text and image blocks get `annotations.audience = ["user"]`;
//! 5. tools with an `outputSchema` also return `structuredContent.result`.
//!
//! Errors at any step become `isError: true` results, never JSON-RPC errors.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use rmcp::model::{
    Annotations, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    InitializeResult, JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, Role,
    ServerConfig, Tool,
};
use rmcp::service::{MaybeSendFuture, RequestContext};
use rmcp::{ErrorData as McpError, Peer, RoleServer, ServerHandler};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::args::Args;
use crate::catalog::{Catalog, CatalogTool};
use crate::reprfmt;
use crate::tool::{ToolContext, ToolError, ToolOutput, ToolRegistry};
use crate::validate::validate_arguments;

/// `serverInfo.name` reported in `initialize`.
pub const SERVER_NAME: &str = "telegram";

/// The default `serverInfo.version`: this crate's version, which the whole workspace shares.
/// The binary passes its own package version in [`ServerOptions::server_version`].
pub const DEFAULT_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Extension key advertised for events support.
pub const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";

/// Default ceiling for one tool call, `TELEGRAM_TOOL_TIMEOUT_SECONDS`.
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(55);

/// Server behaviour switches.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Ceiling for one `tools/call`; `None` means unbounded.
    pub tool_timeout: Option<Duration>,
    /// Advertise `capabilities.extensions["io.modelcontextprotocol/events"]`.
    /// Off by default until the `events/*` methods exist, so clients are not
    /// told about methods that fail.
    pub events_extension: bool,
    /// When set, only these tools are listed and callable; the rest behave
    /// as unknown tools (`TELEGRAM_EXPOSED_TOOLS`).
    pub exposed_tools: Option<HashSet<String>>,
    /// `serverInfo.version` in `initialize` and in the HTTP discovery probe.
    pub server_version: String,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            tool_timeout: Some(DEFAULT_TOOL_TIMEOUT),
            events_extension: false,
            exposed_tools: None,
            server_version: DEFAULT_SERVER_VERSION.to_owned(),
        }
    }
}

/// Errors from assembling a server.
#[derive(Debug, thiserror::Error)]
pub enum ServerBuildError {
    /// A handler was registered for a tool that is not in the catalog.
    #[error("handler registered for unknown tool '{0}'")]
    UnknownHandler(String),
    /// `exposed_tools` names a tool that is not in the catalog.
    #[error("exposed tool list names unknown tool '{0}'")]
    UnknownExposedTool(String),
    /// The static server description could not be built.
    #[error("invalid server description: {0}")]
    Info(String),
}

struct Inner<S> {
    catalog: Arc<Catalog>,
    registry: ToolRegistry<S>,
    state: Arc<S>,
    options: ServerOptions,
    info: ServerConfig,
    listed: Vec<Tool>,
}

/// The Telegram MCP server, generic over the application state `S` that
/// tool handlers receive through [`ToolContext`].
pub struct TelegramMcpServer<S> {
    inner: Arc<Inner<S>>,
}

impl<S> Clone for TelegramMcpServer<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

fn server_config(events_extension: bool, version: &str) -> Result<ServerConfig, ServerBuildError> {
    let mut capabilities = json!({
        "experimental": {},
        "prompts": {"listChanged": false},
        "resources": {"subscribe": false, "listChanged": false},
        "tools": {"listChanged": false},
    });
    if events_extension && let Some(caps) = capabilities.as_object_mut() {
        caps.insert("extensions".to_owned(), json!({ EVENTS_EXTENSION: {} }));
    }
    let info = json!({
        "protocolVersion": ProtocolVersion::LATEST_WITH_INITIALIZE.as_str(),
        "capabilities": capabilities,
        "serverInfo": {"name": SERVER_NAME, "version": version},
    });
    serde_json::from_value::<InitializeResult>(info)
        .map_err(|e| ServerBuildError::Info(e.to_string()))
}

impl<S: Send + Sync + 'static> TelegramMcpServer<S> {
    /// Assembles a server.
    ///
    /// # Errors
    ///
    /// Fails when the registry or the exposed tool list names a tool that
    /// is not in the catalog.
    pub fn new(
        catalog: Arc<Catalog>,
        registry: ToolRegistry<S>,
        state: Arc<S>,
        options: ServerOptions,
    ) -> Result<Self, ServerBuildError> {
        let mut unknown: Vec<&str> = registry
            .names()
            .filter(|name| catalog.get(name).is_none())
            .collect();
        unknown.sort_unstable();
        if let Some(name) = unknown.first() {
            return Err(ServerBuildError::UnknownHandler((*name).to_owned()));
        }
        if let Some(exposed) = &options.exposed_tools {
            let mut unknown: Vec<&String> = exposed
                .iter()
                .filter(|n| catalog.get(n).is_none())
                .collect();
            unknown.sort_unstable();
            if let Some(name) = unknown.first() {
                return Err(ServerBuildError::UnknownExposedTool((*name).clone()));
            }
        }
        let info = server_config(options.events_extension, &options.server_version)?;
        let listed = catalog
            .tools()
            .iter()
            .filter(|t| is_exposed(&options, t.name()))
            .map(|t| t.tool().clone())
            .collect();
        Ok(Self {
            inner: Arc::new(Inner {
                catalog,
                registry,
                state,
                options,
                info,
                listed,
            }),
        })
    }

    /// The version reported to clients.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.inner.options.server_version
    }

    /// Tools served by `tools/list`, in order.
    #[must_use]
    pub fn listed_tools(&self) -> &[Tool] {
        &self.inner.listed
    }

    /// The catalog this server was built from.
    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.inner.catalog
    }

    /// Catalog tools that have no registered handler yet, in catalog order.
    #[must_use]
    pub fn unimplemented_tools(&self) -> Vec<&str> {
        self.inner
            .catalog
            .tools()
            .iter()
            .map(CatalogTool::name)
            .filter(|name| !self.inner.registry.contains(name))
            .collect()
    }

    fn lookup(&self, name: &str) -> Option<&CatalogTool> {
        if !is_exposed(&self.inner.options, name) {
            return None;
        }
        self.inner.catalog.get(name)
    }

    /// Runs one `tools/call` and returns its result. This is the whole call
    /// pipeline without the transport, usable directly in tests.
    pub async fn call_tool_result(
        &self,
        name: &str,
        arguments: Option<JsonObject>,
        cancellation: CancellationToken,
        peer: Option<Peer<RoleServer>>,
    ) -> CallToolResult {
        // The handler gets a child token so that a timeout can stop work it
        // handed off without marking the request itself as cancelled, which
        // would suppress the timeout result.
        let handler_token = cancellation.child_token();
        let call = self.run_tool(
            name,
            arguments.unwrap_or_default(),
            handler_token.clone(),
            peer,
        );
        let result = match self.inner.options.tool_timeout {
            Some(limit) => {
                if let Ok(result) = tokio::time::timeout(limit, call).await {
                    result
                } else {
                    handler_token.cancel();
                    tracing::warn!(
                        tool = name,
                        timeout_s = limit.as_secs_f64(),
                        "tool call timed out"
                    );
                    error_result(format!(
                        "Telegram MCP tool timed out after {}s (code: GEN-TIMEOUT). Completion is \
                         unknown; a write may already have succeeded. Check destination state \
                         before retrying non-idempotent operations.",
                        reprfmt::format_g(limit.as_secs_f64())
                    ))
                }
            }
            None => call.await,
        };
        with_user_audience(result)
    }

    async fn run_tool(
        &self,
        name: &str,
        arguments: JsonObject,
        cancellation: CancellationToken,
        peer: Option<Peer<RoleServer>>,
    ) -> CallToolResult {
        let Some(tool) = self.lookup(name) else {
            return error_result(format!("Unknown tool: {name}"));
        };
        let validated = match validate_arguments(tool.schema(), &arguments) {
            Ok(validated) => validated,
            Err(e) => return error_result(format!("Error executing tool {name}: {e}")),
        };
        let Some(handler) = self.inner.registry.get(name) else {
            return error_result(format!(
                "Error executing tool {name}: {}",
                ToolError::NotImplemented
            ));
        };

        let mut ctx = ToolContext::new(Arc::clone(&self.inner.state), name)
            .with_cancellation(cancellation.clone());
        if let Some(peer) = peer {
            ctx = ctx.with_peer(peer);
        }
        let started = std::time::Instant::now();
        let call =
            AssertUnwindSafe(handler.call(ctx, Args::from_validated(validated))).catch_unwind();
        let outcome = tokio::select! {
            outcome = call => outcome,
            () = cancellation.cancelled() => {
                tracing::debug!(tool = name, "tool call cancelled");
                return error_result(format!("Error executing tool {name}: request cancelled"));
            }
        };
        let duration_ms = started.elapsed().as_millis();
        match outcome {
            Ok(Ok(output)) => {
                tracing::debug!(tool = name, duration_ms, "tool call finished");
                success_result(tool, output)
            }
            Ok(Err(e)) => {
                tracing::debug!(tool = name, duration_ms, error = %e, "tool call failed");
                error_result(format!("Error executing tool {name}: {e}"))
            }
            Err(_) => {
                tracing::error!(tool = name, duration_ms, "tool handler panicked");
                error_result(format!(
                    "Error executing tool {name}: {}",
                    ToolError::internal("the tool handler panicked")
                ))
            }
        }
    }
}

fn is_exposed(options: &ServerOptions, name: &str) -> bool {
    options
        .exposed_tools
        .as_ref()
        .is_none_or(|exposed| exposed.contains(name))
}

fn error_result(text: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text)])
}

fn success_result(tool: &CatalogTool, output: ToolOutput) -> CallToolResult {
    match output {
        ToolOutput::Text(text) => {
            if tool.has_output_schema() {
                let mut result = CallToolResult::success(vec![ContentBlock::text(text.clone())]);
                result.structured_content = Some(json!({ "result": text }));
                result
            } else {
                CallToolResult::success(vec![ContentBlock::text(text)])
            }
        }
        ToolOutput::Error(text) => error_result(text),
        ToolOutput::Content(blocks) => {
            if tool.has_output_schema() {
                // A tool that declares an output schema must return structured
                // output; rich content blocks cannot provide it.
                error_result(
                    "Output validation error: outputSchema defined but no structured output returned"
                        .to_owned(),
                )
            } else {
                CallToolResult::success(blocks)
            }
        }
    }
}

/// Marks every text and image block that has no annotations as intended for
/// the user.
fn with_user_audience(mut result: CallToolResult) -> CallToolResult {
    let audience = || Annotations::default().with_audience(vec![Role::User]);
    for block in &mut result.content {
        match block {
            ContentBlock::Text(text) if text.annotations.is_none() => {
                text.annotations = Some(audience());
            }
            ContentBlock::Image(image) if image.annotations.is_none() => {
                image.annotations = Some(audience());
            }
            _ => {}
        }
    }
    result
}

impl<S: Send + Sync + 'static> ServerHandler for TelegramMcpServer<S> {
    fn get_info(&self) -> ServerConfig {
        self.inner.info.clone()
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + MaybeSendFuture + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(
            self.inner.listed.clone(),
        )))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let result = self
            .call_tool_result(
                &request.name,
                request.arguments,
                context.ct.clone(),
                Some(context.peer.clone()),
            )
            .await;
        Ok(result.into())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.lookup(name).map(|t| t.tool().clone())
    }
}
