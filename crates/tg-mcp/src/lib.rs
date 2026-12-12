//! MCP server layer of the Telegram MCP server.
//!
//! This crate owns everything between the MCP client and the tool
//! implementations:
//!
//! - [`catalog`]: the published tool list (`crates/tg-mcp/data/tools.json`),
//!   embedded and served verbatim by `tools/list`;
//! - [`validate`]: argument validation and coercion, with the error text
//!   returned to clients;
//! - [`tool`]: the [`ToolHandler`] trait, [`ToolContext`] and [`ToolRegistry`]
//!   that tool implementations plug into;
//! - [`server`]: the rmcp [`ServerHandler`](rmcp::ServerHandler) with the
//!   server identity, capabilities and the `tools/call` pipeline;
//! - [`transport`]: stdio and Streamable HTTP;
//! - [`settings`]: CLI flags and environment variables of the server shell.
//!
//! # Plugging in tools
//!
//! ```
//! use std::sync::Arc;
//! use tg_mcp::{Args, Catalog, ChatRef, ServerOptions, TelegramMcpServer, ToolContext, ToolError, ToolRegistry};
//!
//! struct App; // Telegram clients, caches, configuration...
//!
//! async fn get_chat(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
//!     let chat: ChatRef = args.get("chat_id")?;
//!     let _app: &App = ctx.state();
//!     Ok(format!("chat {chat}"))
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut registry = ToolRegistry::new();
//! registry.register("get_chat", get_chat)?;
//! let server = TelegramMcpServer::new(
//!     Catalog::embedded()?,
//!     registry,
//!     Arc::new(App),
//!     ServerOptions::default(),
//! )?;
//! assert!(server.unimplemented_tools().len() < server.catalog().len());
//! # Ok(())
//! # }
//! ```

pub mod args;
pub mod catalog;
pub mod http_security;
pub mod reprfmt;
pub mod schema;
pub mod server;
pub mod settings;
pub mod tool;
pub mod transport;
pub mod validate;

pub use args::{Args, ChatRef};
pub use catalog::{Catalog, CatalogError, CatalogTool};
pub use server::{ServerBuildError, ServerOptions, TelegramMcpServer};
pub use settings::{LogFormat, Settings, SettingsError, Transport};
pub use tool::{
    RegistryError, ToolContext, ToolError, ToolFuture, ToolHandler, ToolOutput, ToolRegistry,
};
pub use transport::{HttpOptions, TransportError};
