//! MTProto 2.0 protocol core (sans-IO).
//!
//! Nothing here performs I/O or reads the clock: time and randomness are inputs, so every state
//! machine can be driven deterministically in tests.
//!
//! - [`handshake`]: auth key creation (`req_pq_multi` … `set_client_DH_params`).
//! - [`plain`]: unencrypted envelope used by the handshake.
//! - [`session`]: message ids, sequence numbers, salts, packing and incoming dispatch for an
//!   established auth key.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

pub mod handshake;
pub mod plain;
pub mod session;
