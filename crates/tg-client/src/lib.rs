//! High-level Telegram client API used by the MCP tools.

pub mod call;
pub mod client;
pub mod dialogs;
pub mod entity;
pub mod error;
pub mod messages;
pub mod net;
pub mod ops;
pub mod store;
#[cfg(any(test, feature = "testkit"))]
pub mod testkit;
pub mod text;
pub mod updates;

pub use call::{CallOpts, FloodCache, RawInvoke, RetryPolicy, call_raw};
pub use client::{Client, ClientConfig, DcAuth, InitParams, Network, Store};
pub use dialogs::{Dialog, DialogParams, DialogsIter};
pub use entity::{Entity, PeerRef, ResolveError};
pub use error::{Error, RpcError};
pub use messages::{IterParams, Message, MessagesIter};
pub use net::TcpNetwork;
pub use ops::{SendOptions, random_id};
pub use store::SessionStore;
