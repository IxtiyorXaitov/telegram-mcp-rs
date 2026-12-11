//! High-level Telegram client API used by the MCP tools.

pub mod call;
pub mod error;

pub use call::{CallOpts, FloodCache, RawInvoke, RetryPolicy, call_raw};
pub use error::{Error, RpcError};
