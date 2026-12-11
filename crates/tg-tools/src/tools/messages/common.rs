//! needs and that `crate::app` does not do yet: the forum-topic gate of tools that are not
//! `topic_aware`, and the blocklist redaction of write replies.

use serde_json::Value;
use tg_core::policy::{BLOCKLIST_REDACTED_RESPONSE, PolicyAction, topic_limited_tool_message};
use tg_mcp::Args;

use crate::app::{App, Target, core_entity, resolve_entity, validate_target};
use crate::runtime::Account;

/// `_topic_limit_for_param`: the forum topics the chat named by `target` is limited to.
pub(crate) async fn topic_limit(
    app: &App,
    acc: &Account,
    target: &Target,
) -> Option<std::collections::BTreeSet<tg_core::strconv::WideInt>> {
    let topics = app.policy.topics();
    if !topics.enabled() {
        return None;
    }
    if !matches!(target, Target::Handle(_)) && !topics.need_entity() {
        return app.policy.allowed_topics(Some(target.ident()), None);
    }
    let entity = resolve_entity(acc, target)
        .await
        .ok()
        .map(|e| core_entity(&e));
    app.policy
        .allowed_topics(Some(target.ident()), entity.as_ref())
}

/// `validate_id(param)` for one chat argument, with the topic gate of a tool that is not
/// `topic_aware`. `Err` is the reply to return.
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
    topic_aware: bool,
) -> Result<Target, String> {
    let target = validate_target(app, Some(acc), tool, param, value, action).await?;
    if !topic_aware && let Some(topics) = topic_limit(app, acc, &target).await {
        let err = topic_limited_tool_message(&target, &topics, tool);
        return Err(tg_core::errors::privacy_refusal(tool, Some(&err)));
    }
    Ok(target)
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
