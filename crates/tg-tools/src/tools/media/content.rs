//! Results that may carry images, and `with_account` for such tools.

use std::future::Future;
use std::sync::Arc;

use serde_json::{Value, json};
use tg_mcp::{ToolError, ToolOutput};

use super::util;
use crate::app::App;
use crate::runtime::Account;

/// An MCP image content block.
pub(crate) fn image_block(data: &[u8], format: &str) -> Value {
    json!({"type": "image", "data": util::base64(data), "mimeType": format!("image/{format}")})
}

/// An MCP text content block.
pub(crate) fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// What one account's run of a tool that may return images produced.
pub(crate) enum Reply {
    /// Plain text.
    Text(String),
    /// Content blocks (text and images).
    Blocks(Vec<Value>),
}

impl Reply {
    fn into_blocks(self) -> Vec<Value> {
        match self {
            Self::Text(t) => vec![text_block(&t)],
            Self::Blocks(b) => b,
        }
    }
}

fn to_output(blocks: Vec<Value>) -> Result<ToolOutput, ToolError> {
    serde_json::from_value(Value::Array(blocks))
        .map(ToolOutput::Content)
        .map_err(|e| ToolError::internal(e.to_string()))
}

/// Runs a read-only tool whose result may hold images on the chosen accounts: a fan-out
/// over several accounts labels each result, as a list when any of them is not text.
pub(crate) async fn with_account_content<F, Fut>(
    app: &App,
    account: Option<String>,
    f: F,
) -> Result<ToolOutput, ToolError>
where
    F: Fn(Arc<Account>) -> Fut,
    Fut: Future<Output = Result<Reply, ToolError>>,
{
    if account.is_some() || !app.accounts.is_multi() {
        let acc = app.account(account.as_deref()).map_err(ToolError::Failed)?;
        return match f(acc).await? {
            Reply::Text(t) => Ok(ToolOutput::Text(t)),
            Reply::Blocks(b) => to_output(b),
        };
    }
    let runs = app.accounts.entries().into_iter().map(|(label, account)| {
        let fut = account.map(&f);
        async move {
            let fut = match fut {
                Ok(fut) => fut,
                Err(reason) => return (label, Reply::Text(reason), true),
            };
            match fut.await {
                Ok(r) => (label, r, false),
                Err(e) => (label, Reply::Text(e.to_string()), true),
            }
        }
    });
    let results = futures::future::join_all(runs).await;
    let all_text = results.iter().all(|(_, r, _)| matches!(r, Reply::Text(_)));
    if all_text {
        let joined = results
            .iter()
            .map(|(label, r, _)| match r {
                Reply::Text(t) => format!("[{label}]\n{t}"),
                Reply::Blocks(_) => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        if results.iter().all(|(_, _, failed)| *failed) {
            return Err(ToolError::Failed(joined));
        }
        return Ok(ToolOutput::Text(joined));
    }
    let mut blocks = Vec::new();
    for (label, r, _) in results {
        blocks.push(text_block(&format!("[{label}]")));
        blocks.extend(r.into_blocks());
    }
    to_output(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_become_mcp_content() {
        let out = to_output(vec![text_block("a"), image_block(b"xyz", "jpeg")]);
        let Ok(ToolOutput::Content(blocks)) = out else {
            panic!("expected content blocks");
        };
        assert_eq!(blocks.len(), 2);
        let shown = serde_json::to_value(&blocks).unwrap_or_default();
        assert_eq!(shown[1]["mimeType"], "image/jpeg");
        assert_eq!(shown[1]["data"], "eHl6");
    }
}
