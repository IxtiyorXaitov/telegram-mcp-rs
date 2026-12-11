//! Generated Telegram API types (`schema/api.tl`) and RPC error classification.
//!
//! The TL runtime lives in `tl-mtproto` and is re-exported here, so generated code and callers use
//! `tl_api::runtime::*`.

pub use tl_mtproto::{RawVec, pretty, runtime};

/// MTProto service types (`mtproto.tl`).
pub use tl_mtproto as mtproto;

#[allow(
    missing_docs,
    clippy::all,
    clippy::pedantic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    unreachable_pub,
    unused_imports,
    non_snake_case
)]
mod generated;

pub mod errors;

pub use generated::{LAYER, decode_any, enums, functions, types};
