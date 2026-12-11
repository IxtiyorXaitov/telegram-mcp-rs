//! Argument validation against recorded expectations.
//!
//! `fixtures/validation_golden.json` covers every tool called with no
//! arguments and a battery of awkward values for one parameter of each schema
//! shape. Each case records either the validated arguments or the exact error
//! text.
//!
//! The cases go through the full `tools/call` pipeline: an echo handler is
//! registered for every tool and returns the validated arguments as JSON.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value};
use tg_mcp::{
    Args, Catalog, ServerOptions, TelegramMcpServer, ToolContext, ToolError, ToolRegistry,
};
use tokio_util::sync::CancellationToken;

const FIXTURE: &str = include_str!("fixtures/validation_golden.json");

async fn echo(_ctx: ToolContext<()>, args: Args) -> Result<String, ToolError> {
    Ok(Value::Object(args.into_map()).to_string())
}

fn echo_server() -> TelegramMcpServer<()> {
    let catalog = Catalog::embedded().unwrap();
    let mut registry = ToolRegistry::new();
    for tool in catalog.tools() {
        registry.register(tool.name(), echo).unwrap();
    }
    TelegramMcpServer::new(catalog, registry, Arc::new(()), ServerOptions::default()).unwrap()
}

fn text_of(result: &CallToolResult) -> &str {
    match result.content.as_slice() {
        [ContentBlock::Text(text)] => &text.text,
        other => panic!("expected one text block, got {other:?}"),
    }
}

#[tokio::test]
async fn validation_matches_golden_cases() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() > 1000, "fixture looks truncated");
    let server = echo_server();

    let mut failures = Vec::new();
    let mut checked = 0;
    for case in cases {
        let tool = case["tool"].as_str().unwrap();
        let arguments: Map<String, Value> = case["arguments"].as_object().unwrap().clone();
        let result = server
            .call_tool_result(
                tool,
                Some(arguments.clone()),
                CancellationToken::new(),
                None,
            )
            .await;
        let text = text_of(&result);
        let is_error = result.is_error == Some(true);

        if case.get("deviation").is_some() {
            // Non-finite floats are rejected as not finite.
            if !is_error || !text.contains("Input should be a finite number") {
                failures.push(format!(
                    "{tool} {arguments:?}: expected a finite_number error, got {text}"
                ));
            }
            continue;
        }

        checked += 1;
        if case["ok"].as_bool().unwrap() {
            let expected = &case["validated"];
            let actual: Option<Value> = (!is_error).then(|| serde_json::from_str(text).unwrap());
            if actual.as_ref() != Some(expected) {
                failures.push(format!(
                    "{tool} {arguments:?}\n  expected {expected}\n  actual   {text}"
                ));
            }
        } else {
            let expected = case["error"].as_str().unwrap();
            if !is_error || text != expected {
                failures.push(format!(
                    "{tool} {arguments:?}\n  expected {expected:?}\n  actual   {text:?}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {checked} cases differ:\n{}",
        failures.len(),
        failures
            .iter()
            .take(15)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
