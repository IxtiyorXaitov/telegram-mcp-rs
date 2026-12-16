//! Policy, sanitization, flood gate, audit and formatting shared by tools.
//!
//! Everything here is network-free. These rules fix the exact message texts and JSON bytes
//! that clients see.
//!
//! - [`account`]: account labels and account selection.
//! - [`ids`]: marked IDs and entity facts.
//! - [`policy`]: chat allowlist, blocklist, forum-topic limits, read-status list.
//! - [`validate`]: the `validate_id` gate that every chat-taking tool runs first.
//! - [`aliases`]: saved contact aliases and free-text references.
//! - [`files`]: file-root security, extension and size limits, exposed-tool selection.
//! - [`floodgate`]: proactive rate-limit gate and reactive circuit breaker.
//! - [`errors`]: error codes and error replies.
//! - [`format`], [`time`], [`sanitize`], [`json`]: output formatting.
//! - [`audit`]: the metadata-only audit log.
//! - [`envfile`], [`secrets`]: the settings file and the secrets kept in the credential store.
//! - [`peer_text`], [`strconv`], [`unicode`]: text parsing, number formatting, Unicode rules.
//! - [`userdirs`]: per-user home, cache and state folders.

pub mod account;
pub mod aliases;
pub mod audit;
pub mod envfile;
pub mod errors;
pub mod files;
pub mod floodgate;
pub mod format;
pub mod ids;
pub mod json;
pub mod peer_text;
pub mod policy;
pub mod sanitize;
pub mod secrets;
pub mod strconv;
pub mod time;
pub mod unicode;
pub mod userdirs;
pub mod validate;

#[cfg(test)]
mod goldens;
