//! Argument helpers shared by the message tools: `validate_id` for one chat argument and the
//! blocklist redaction of write replies.

use serde_json::Value;
use tg_core::policy::{BLOCKLIST_REDACTED_RESPONSE, PolicyAction};
use tg_mcp::Args;

use crate::app::{App, Target, validate_target};
use crate::runtime::Account;

/// `validate_id(param)` for one chat argument (the forum-topic gate included). `Err` is the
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

/// `with_account(readonly=False)`: a write tool's reply is replaced when one of its chat
/// targets is on the blocklist (the action itself still ran).
pub(crate) fn redact_blocked(app: &App, targets: &[&Target], reply: String) -> String {
    if targets
        .iter()
        .any(|t| app.policy.is_blocked(Some(t.ident()), None))
    {
        BLOCKLIST_REDACTED_RESPONSE.to_owned()
    } else {
        reply
    }
}
