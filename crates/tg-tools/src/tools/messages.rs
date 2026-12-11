//! `messages_more`).
//!
//! - [`common`]: the parts of `validate_id` / `with_account` the shared layer leaves out
//!   (the forum-topic gate and the blocklist redaction of write replies).
//! - [`render`]: `message_to_dict`, `format_message_line` and the forum-topic helpers.
//! - [`rich`]: reading rich (block-format) messages.
//! - [`read`]: `get_messages`, `list_messages`, `get_message_context`, `get_scheduled_messages`.
//! - [`send`]: sending and editing text, scheduled messages, send-as.
//! - [`buttons`]: inline keyboards.
//! - [`manage`]: forwarding, deleting, pinning, typing.

use tg_mcp::{RegistryError, ToolRegistry};

use crate::app::App;

pub(crate) mod buttons;
pub(crate) mod common;
pub(crate) mod manage;
pub(crate) mod prefetch;
pub(crate) mod read;
pub(crate) mod render;
pub(crate) mod rich;
pub(crate) mod send;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    read::register(reg)?;
    send::register(reg)?;
    buttons::register(reg)?;
    manage::register(reg)?;
    Ok(())
}
