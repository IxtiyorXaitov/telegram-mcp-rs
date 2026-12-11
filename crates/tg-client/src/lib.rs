//! High-level Telegram client API used by the MCP tools.

pub mod call;
pub mod client;
pub mod error;
pub mod net;
pub mod updates;

pub use call::{CallOpts, FloodCache, RawInvoke, RetryPolicy, call_raw};
pub use client::{Client, ClientConfig, DcAuth, InitParams, Network, Store};
pub use error::{Error, RpcError};
pub use net::TcpNetwork;
