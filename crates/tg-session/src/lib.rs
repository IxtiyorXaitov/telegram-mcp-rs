//! Memory-first session state persisted in redb; import of string sessions and `.session` files.
//!
//! - [`Store`]: per-account session state (DC auth keys, update state, peer cache, sent files).
//!   Reads come from memory; a persistent store writes changes to one redb file through a
//!   single writer task, with durable commits for critical data and group commits for caches.
//!   Secrets are encrypted at rest (see [`crypto`]).
//! - [`StringSession`]: codec for the portable session string (version `1`).
//! - [`SqliteSessionFile`]: read-only importer for SQLite `.session` files.
//! - [`peer`]: marked peer ids and lookup-key parsing.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

mod codec;
pub mod crypto;
mod error;
mod model;
pub mod peer;
mod sqlite_file;
mod store;
mod string_session;

pub use crypto::{KeyChain, KeyContext, KeyFile, KeyProvider, Passphrase, StaticKey, StoreKey};
pub use error::{CodecError, ImportError, KeyError, StoreError, StringSessionError};
pub use model::{
    DcAuth, DcOption, FutureSalt, LoginToken, PeerEntry, SelfUser, SentFile, SentFileKey,
    SentFileKind, SessionData, UpdateState,
};
pub use peer::{InputPeerRef, PeerKind};
pub use sqlite_file::{
    EntityRow, SentFileRow, SqliteSessionFile, UpdateStateRow, session_file_path,
};
pub use store::{
    DEFAULT_PEER_CAPACITY, DEFAULT_SENT_FILE_CAPACITY, PeerKey, SCHEMA_VERSION, Store, StoreConfig,
    account_store_path,
};
pub use string_session::StringSession;
pub use tg_crypto::AuthKey;
