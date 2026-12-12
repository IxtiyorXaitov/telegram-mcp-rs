//! TL runtime (traits, cursor, primitives, reflection for `to_dict` / `str()`) and the generated
//! MTProto service types from `schema/mtproto.tl`.
#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

// Formatting of already-decoded values: inputs are bounded (i32 timestamps, f64 exponents within
// ±324), so plain arithmetic cannot overflow here.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub mod pretty;
pub mod runtime;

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

pub use generated::{decode_any, enums, functions, types};
pub use runtime::RawVec;
