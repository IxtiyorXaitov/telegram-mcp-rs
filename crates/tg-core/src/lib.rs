//! Policy, sanitization, flood gate, audit and formatting shared by tools.
//!
//! differences are listed in `CHANGELOG.md`.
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

pub mod account;
pub mod aliases;
pub mod audit;
pub mod errors;
pub mod files;
pub mod floodgate;
pub mod format;
pub mod ids;
pub mod json;
pub mod policy;
pub mod strconv;
pub mod sanitize;
pub mod peer_text;
pub mod time;
pub mod unicode;
pub mod validate;

#[cfg(test)]
mod goldens;
