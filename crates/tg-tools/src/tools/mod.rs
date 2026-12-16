//! Tool handlers, one module per tool group.

use tg_mcp::{RegistryError, ToolRegistry};

use crate::app::App;

pub mod accounts;
pub mod chat_settings;
pub mod chats;
pub mod communities;
pub mod contacts;
pub mod custom_emoji;
pub mod events;
pub mod folders;
pub mod groups;
pub mod invites;
pub mod media;
pub mod messages;
pub mod messages_more;
pub mod people;
pub mod profile;
pub mod sessions;
pub mod stats;
pub mod stories;
#[cfg(test)]
mod test_users;
pub mod transcription;
mod when;

/// Registers every implemented tool.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    accounts::register(reg)?;
    chat_settings::register(reg)?;
    chats::register(reg)?;
    communities::register(reg)?;
    contacts::register(reg)?;
    custom_emoji::register(reg)?;
    events::register(reg)?;
    folders::register(reg)?;
    groups::register(reg)?;
    invites::register(reg)?;
    media::register(reg)?;
    messages::register(reg)?;
    messages_more::register(reg)?;
    people::register(reg)?;
    profile::register(reg)?;
    sessions::register(reg)?;
    stats::register(reg)?;
    stories::register(reg)?;
    transcription::register(reg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use tg_mcp::{Catalog, ToolRegistry};

    use crate::app::App;

    #[test]
    fn every_catalog_tool_has_a_handler() {
        let Ok(catalog) = Catalog::embedded() else {
            panic!("embedded catalog does not load");
        };
        let mut reg = ToolRegistry::<App>::new();
        assert!(super::register(&mut reg).is_ok());
        let published: BTreeSet<&str> = catalog
            .tools()
            .iter()
            .map(tg_mcp::CatalogTool::name)
            .collect();
        let registered: BTreeSet<&str> = reg.names().collect();
        let missing: Vec<&&str> = published.difference(&registered).collect();
        let unknown: Vec<&&str> = registered.difference(&published).collect();
        assert!(missing.is_empty(), "no handler: {missing:?}");
        assert!(unknown.is_empty(), "not in the catalog: {unknown:?}");
        assert_eq!(registered.len(), 206);
    }
}
