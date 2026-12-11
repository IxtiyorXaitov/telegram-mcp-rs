//! The interface between the MCP layer and tool implementations.
//!
//! A tool is an async function
//!
//! ```text
//! async fn send_message(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError>
//! ```
//!
//! registered by name in a [`ToolRegistry`]. The server validates the call
//! arguments against the tool's published schema before the handler runs, so
//! handlers only deal with well-typed [`Args`]. `App` is whatever shared state
//! the handlers need (the Telegram clients, configuration, caches); the MCP
//! layer never looks inside it.
//!
//! Return values:
//! - `Ok(text)` becomes a normal result. Most expected failures (flood waits,
//!   missing chats, ...) are reported this way, as ordinary text.
//! - `Err(ToolError)` is for failures the tool cannot describe itself and
//!   becomes an `isError: true` result reading
//!   `Error executing tool <name>: <message>`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use hashbrown::HashMap;
use rmcp::model::ContentBlock;
use rmcp::{Peer, RoleServer};
use tokio_util::sync::CancellationToken;

use crate::args::Args;

/// Per-call context handed to a tool handler.
///
/// Cloning is cheap (reference counts only).
pub struct ToolContext<S> {
    state: Arc<S>,
    tool: Arc<str>,
    cancellation: CancellationToken,
    peer: Option<Peer<RoleServer>>,
}

impl<S> Clone for ToolContext<S> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            tool: Arc::clone(&self.tool),
            cancellation: self.cancellation.clone(),
            peer: self.peer.clone(),
        }
    }
}

impl<S> ToolContext<S> {
    /// Builds a context outside of a live MCP session, e.g. in tests.
    #[must_use]
    pub fn new(state: Arc<S>, tool: &str) -> Self {
        Self {
            state,
            tool: Arc::from(tool),
            cancellation: CancellationToken::new(),
            peer: None,
        }
    }

    /// Replaces the cancellation token.
    #[must_use]
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Attaches the connected client.
    #[must_use]
    pub fn with_peer(mut self, peer: Peer<RoleServer>) -> Self {
        self.peer = Some(peer);
        self
    }

    /// Shared application state.
    #[must_use]
    pub fn state(&self) -> &S {
        &self.state
    }

    /// Shared application state, as an `Arc` for moving into spawned tasks.
    #[must_use]
    pub fn state_arc(&self) -> Arc<S> {
        Arc::clone(&self.state)
    }

    /// Name of the tool being called.
    #[must_use]
    pub fn tool_name(&self) -> &str {
        &self.tool
    }

    /// Cancelled when the client cancels the request, the call times out, or
    /// the server shuts down. The server also drops the handler future in
    /// those cases; the token is for work handed off to other tasks.
    #[must_use]
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// The connected MCP client, for server-to-client requests such as
    /// `roots/list`. `None` outside a live session.
    #[must_use]
    pub fn peer(&self) -> Option<&Peer<RoleServer>> {
        self.peer.as_ref()
    }
}

/// What a tool returns on success.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolOutput {
    /// Plain text: the `-> str` tools, which is all but a handful.
    Text(String),
    /// Raw content blocks, for the tools that return images
    /// (`open_photo`, `get_photo_sheet`, `view_video`, `inspect_document`,
    /// `preview_custom_emoji`). Only valid for tools published without an
    /// `outputSchema`.
    Content(Vec<ContentBlock>),
    /// A failure reply: the text is shown as is, with `isError` set.
    Error(String),
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for ToolOutput {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<Vec<ContentBlock>> for ToolOutput {
    fn from(blocks: Vec<ContentBlock>) -> Self {
        Self::Content(blocks)
    }
}

/// A tool failure that escapes the handler.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    /// The tool failed; the message is shown to the client as is.
    #[error("{0}")]
    Failed(String),
    /// No handler has been registered for this tool yet.
    #[error("this tool is not implemented in this build yet")]
    NotImplemented,
    /// A bug in the handler (for example asking for an argument the schema
    /// does not declare).
    #[error("internal error: {0}")]
    Internal(String),
}

impl ToolError {
    /// A tool failure with a client-visible message.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }

    /// A handler bug.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }
}

/// Boxed future returned by [`ToolHandler::call`].
pub type ToolFuture = Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send>>;

/// A tool implementation.
///
/// Implemented automatically for any
/// `Fn(ToolContext<S>, Args) -> impl Future<Output = Result<O, ToolError>>`
/// where `O: Into<ToolOutput>`, which covers plain `async fn`s returning
/// `Result<String, ToolError>`.
pub trait ToolHandler<S>: Send + Sync + 'static {
    /// Runs the tool. Must be cancel-safe: the future is dropped when the
    /// call is cancelled or times out.
    fn call(&self, ctx: ToolContext<S>, args: Args) -> ToolFuture;
}

impl<S, F, Fut, O> ToolHandler<S> for F
where
    S: 'static,
    F: Fn(ToolContext<S>, Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<O, ToolError>> + Send + 'static,
    O: Into<ToolOutput>,
{
    fn call(&self, ctx: ToolContext<S>, args: Args) -> ToolFuture {
        let future = self(ctx, args);
        Box::pin(async move { future.await.map(Into::into) })
    }
}

/// Errors from building a [`ToolRegistry`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// A handler was registered twice under the same name.
    #[error("tool '{0}' is registered twice")]
    Duplicate(String),
    /// A handler name does not exist in the published tool catalog.
    #[error("tool '{0}' is not part of the published tool catalog")]
    UnknownTool(String),
}

/// Tool handlers keyed by tool name.
pub struct ToolRegistry<S> {
    handlers: HashMap<String, Arc<dyn ToolHandler<S>>>,
}

impl<S> Default for ToolRegistry<S> {
    fn default() -> Self {
        Self {
            handlers: HashMap::new(),
        }
    }
}

impl<S: 'static> ToolRegistry<S> {
    /// An empty registry: every tool answers "not implemented".
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `handler` for the tool `name`.
    ///
    /// Names are checked against the catalog when the server is built.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::Duplicate`] if `name` already has a handler.
    pub fn register(
        &mut self,
        name: &str,
        handler: impl ToolHandler<S>,
    ) -> Result<&mut Self, RegistryError> {
        if self.handlers.contains_key(name) {
            return Err(RegistryError::Duplicate(name.to_owned()));
        }
        self.handlers.insert(name.to_owned(), Arc::new(handler));
        Ok(self)
    }

    /// The handler registered for `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolHandler<S>>> {
        self.handlers.get(name).cloned()
    }

    /// Whether `name` has a handler.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.handlers.contains_key(name)
    }

    /// Names with a registered handler, in no particular order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.handlers.keys().map(String::as_str)
    }

    /// Number of registered handlers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.handlers.len()
    }

    /// Whether no handler is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }
}
