//! Message tools up to `send_typing`; the rest is in `messages_more`.
//!
//! - [`common`]: argument helpers shared by the message tools.

//! - [`render`]: `message_to_dict`, `format_message_line` and the forum-topic helpers.
//! - [`rich`]: reading rich (block-format) messages.
//! - [`read`]: `get_messages`, `list_messages`, `get_message_context`, `get_scheduled_messages`.
//! - [`send`]: sending and editing text, scheduled messages, send-as.
//! - [`buttons`]: inline keyboards.
//! - [`manage`]: forwarding, deleting, pinning, typing.
//! - [`filters`]: media filters and date bounds of the search tools.
//! - [`insights`]: translation, unread mentions and reactions, comments, poll results, read
//!   times, media counts and views.
//! - [`saved`]: Saved Messages dialogs, history and tags.
//! - [`outgoing`]: sending scheduled messages now, rescheduling, locations and dice.

use tg_mcp::{RegistryError, ToolRegistry};

use crate::app::App;

pub(crate) mod buttons;
pub(crate) mod common;
pub(crate) mod filters;
pub(crate) mod insights;
pub(crate) mod manage;
pub(crate) mod outgoing;
pub(crate) mod prefetch;
pub(crate) mod read;
pub(crate) mod render;
pub(crate) mod rich;
pub(crate) mod saved;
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
    insights::register(reg)?;
    saved::register(reg)?;
    outgoing::register(reg)?;
    Ok(())
}
