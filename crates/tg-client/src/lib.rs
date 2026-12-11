//! High-level Telegram client API used by the MCP tools.

pub mod call;
pub mod client;
pub mod entity;
pub mod error;
pub mod net;
pub mod store;
pub mod updates;

pub use call::{CallOpts, FloodCache, RawInvoke, RetryPolicy, call_raw};
pub use client::{Client, ClientConfig, DcAuth, InitParams, Network, Store};
pub use entity::{Entity, PeerRef, ResolveError};
pub use error::{Error, RpcError};
pub use net::TcpNetwork;
pub use store::SessionStore;
