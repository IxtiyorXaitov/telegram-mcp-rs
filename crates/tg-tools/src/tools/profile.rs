
use tg_mcp::{RegistryError, ToolRegistry};

use crate::app::App;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(_reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    Ok(())
}
