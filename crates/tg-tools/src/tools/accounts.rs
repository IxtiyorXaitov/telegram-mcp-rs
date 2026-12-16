//! `list_accounts`: the configured Telegram accounts and who each one is logged in as.

use std::fmt::Write as _;

use tg_core::sanitize::sanitize_name;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::enums;

use crate::app::App;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("list_accounts", list_accounts)?;
    Ok(())
}

/// Short lowercase name of a user status (`online`, `lastweek`, ...).
fn status_name(s: &enums::UserStatus) -> &'static str {
    match s {
        enums::UserStatus::Empty => "empty",
        enums::UserStatus::Online(_) => "online",
        enums::UserStatus::Offline(_) => "offline",
        enums::UserStatus::Recently(_) => "recently",
        enums::UserStatus::LastWeek(_) => "lastweek",
        enums::UserStatus::LastMonth(_) => "lastmonth",
        enums::UserStatus::Hidden => "hidden",
        _ => "unknown",
    }
}

async fn list_accounts(ctx: ToolContext<App>, _args: Args) -> Result<String, ToolError> {
    let mut lines = String::new();
    for (i, (label, acc)) in ctx.state().accounts.entries().into_iter().enumerate() {
        if i > 0 {
            lines.push('\n');
        }
        let acc = match acc {
            Ok(acc) => acc,
            Err(reason) => {
                let reason = reason.strip_prefix("Error: ").unwrap_or(&reason);
                let _ = write!(lines, "{label}: not connected ({reason})");
                continue;
            }
        };
        match acc.client.get_me().await {
            Ok(Some(me)) => {
                let raw = format!(
                    "{} {}",
                    me.first_name.as_deref().unwrap_or(""),
                    me.last_name.as_deref().unwrap_or("")
                );
                let raw = raw.trim();
                let name = sanitize_name(if raw.is_empty() { "Unknown" } else { raw });
                let phone = me.phone.as_deref().unwrap_or("N/A");
                let status = me.status.as_ref().map_or("unknown", status_name);
                let _ = write!(lines, "{}: {name} (+{phone}) — {status}", acc.label);
            }
            _ => {
                let _ = write!(lines, "{}: (unable to fetch profile)", acc.label);
            }
        }
    }
    Ok(lines)
}
