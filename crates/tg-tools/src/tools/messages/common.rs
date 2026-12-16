//! Argument helpers shared by the message tools.

use serde_json::Value;
use tg_core::policy::PolicyAction;
use tg_mcp::Args;

use crate::app::{App, Target, validate_target};
use crate::runtime::Account;

/// Checks one chat argument with [`validate_target`] (the forum-topic gate included). `Err` is the
/// reply to return.
///
/// # Errors
/// The validation or privacy reply.
pub(crate) async fn chat_arg(
    app: &App,
    acc: &Account,
    tool: &str,
    param: &str,
    value: &Value,
    action: PolicyAction,
) -> Result<Target, String> {
    validate_target(app, Some(acc), tool, param, value, action).await
}

/// The raw value of an argument (`null` when missing).
pub(crate) fn raw_arg(args: &Args, name: &str) -> Value {
    args.raw(name).cloned().unwrap_or(Value::Null)
}

/// Checks and resolves an optional user or chat argument that is not the chat acted on (such
/// as `from_user` or `send_as`): `Ok(None)` when it is missing, `Err` is the reply.
///
/// # Errors
/// The validation, privacy or resolution reply.
pub(crate) async fn opt_peer_arg(
    app: &App,
    acc: &Account,
    tool: &str,
    param: &str,
    value: &Value,
    action: PolicyAction,
) -> Result<Option<tg_client::Entity>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let target = validate_target(app, Some(acc), tool, param, value, action).await?;
    crate::app::resolve_entity(acc, &target)
        .await
        .map(Some)
        .map_err(|e| crate::app::error_reply(tool, &e))
}
