
use tg_mcp::{RegistryError, ToolRegistry};

use crate::app::App;

pub mod accounts;
pub mod chats;
pub mod communities;
pub mod contacts;
pub mod custom_emoji;
pub mod events;
pub mod folders;
pub mod groups;
pub mod media;
pub mod messages;
pub mod messages_more;
pub mod profile;
pub mod stats;
pub mod transcription;

/// Registers every implemented tool.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    accounts::register(reg)?;
    chats::register(reg)?;
    communities::register(reg)?;
    contacts::register(reg)?;
    custom_emoji::register(reg)?;
    events::register(reg)?;
    folders::register(reg)?;
    groups::register(reg)?;
    media::register(reg)?;
    messages::register(reg)?;
    messages_more::register(reg)?;
    profile::register(reg)?;
    stats::register(reg)?;
    transcription::register(reg)?;
    Ok(())
}
