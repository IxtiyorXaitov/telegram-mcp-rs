//! `tools/list` serves the embedded tool catalog unchanged.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;
use tg_mcp::catalog::TOOLS_JSON;
use tg_mcp::{Catalog, ServerBuildError, ServerOptions, TelegramMcpServer, ToolRegistry};

fn published() -> Vec<Value> {
    let document: Value = serde_json::from_str(TOOLS_JSON).unwrap();
    document["tools"].as_array().unwrap().clone()
}

#[test]
fn every_tool_serializes_exactly_as_published() {
    let catalog = Catalog::embedded().unwrap();
    let published = published();
    assert_eq!(catalog.len(), 171);
    assert_eq!(published.len(), catalog.len());

    let server = TelegramMcpServer::new(
        Arc::clone(&catalog),
        ToolRegistry::<()>::new(),
        Arc::new(()),
        ServerOptions::default(),
    )
    .unwrap();
    let listed = server.listed_tools();
    assert_eq!(listed.len(), published.len());

    for (tool, expected) in listed.iter().zip(&published) {
        // Compare serialized text, not just values: key order is part of
        // what clients (and snapshot tests) see.
        let actual = serde_json::to_string(tool).unwrap();
        let expected = serde_json::to_string(expected).unwrap();
        assert_eq!(actual, expected, "tool {} differs", tool.name);
    }
}

#[test]
fn every_tool_states_all_four_hints() {
    // Clients and directories read the hints literally, so none is left to its default.
    for tool in published() {
        let name = tool["name"].as_str().unwrap();
        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                tool["annotations"][hint].is_boolean(),
                "{name} has no boolean {hint}"
            );
        }
        if tool["annotations"]["readOnlyHint"] == Value::Bool(true) {
            assert_eq!(
                tool["annotations"]["destructiveHint"],
                Value::Bool(false),
                "{name} reads only, so it cannot be destructive"
            );
        }
    }
}

#[test]
fn catalog_metadata_is_derived_from_the_document() {
    let catalog = Catalog::embedded().unwrap();
    let send_message = catalog.get("send_message").unwrap();
    assert!(send_message.has_output_schema());
    assert!(!send_message.read_only());
    assert_eq!(send_message.schema().title, "send_messageArguments");

    let open_photo = catalog.get("open_photo").unwrap();
    assert!(!open_photo.has_output_schema());
    assert!(open_photo.read_only());

    let without_output: HashSet<&str> = catalog
        .tools()
        .iter()
        .filter(|t| !t.has_output_schema())
        .map(tg_mcp::CatalogTool::name)
        .collect();
    let expected: HashSet<&str> = [
        "get_photo_sheet",
        "inspect_document",
        "open_photo",
        "preview_custom_emoji",
        "view_video",
    ]
    .into_iter()
    .collect();
    assert_eq!(without_output, expected);

    // These write files or create invite links, so they must not claim to be
    // read-only.
    for name in [
        "export_unread_messages",
        "export_chat_invite",
        "get_invite_link",
    ] {
        let raw = catalog.get(name).unwrap().raw();
        assert_eq!(
            raw["annotations"]["readOnlyHint"],
            Value::Bool(false),
            "{name}"
        );
    }
}

#[test]
fn registry_and_exposure_are_checked_against_the_catalog() {
    let catalog = Catalog::embedded().unwrap();

    let mut registry = ToolRegistry::<()>::new();
    registry
        .register("no_such_tool", |_ctx, _args| async {
            Ok::<_, tg_mcp::ToolError>("x")
        })
        .unwrap();
    let err = TelegramMcpServer::new(
        Arc::clone(&catalog),
        registry,
        Arc::new(()),
        ServerOptions::default(),
    )
    .err()
    .unwrap();
    assert!(matches!(err, ServerBuildError::UnknownHandler(name) if name == "no_such_tool"));

    let mut registry = ToolRegistry::<()>::new();
    registry
        .register("get_me", |_ctx, _args| async {
            Ok::<_, tg_mcp::ToolError>("me")
        })
        .unwrap();
    assert!(
        registry
            .register("get_me", |_ctx, _args| async {
                Ok::<_, tg_mcp::ToolError>("me")
            })
            .is_err()
    );

    let options = ServerOptions {
        exposed_tools: Some(["get_me".to_owned(), "list_chats".to_owned()].into()),
        ..ServerOptions::default()
    };
    let server =
        TelegramMcpServer::new(Arc::clone(&catalog), registry, Arc::new(()), options).unwrap();
    let names: Vec<&str> = server
        .listed_tools()
        .iter()
        .map(|t| t.name.as_ref())
        .collect();
    // Catalog order is kept.
    let expected: Vec<&str> = catalog
        .tools()
        .iter()
        .map(tg_mcp::CatalogTool::name)
        .filter(|n| *n == "get_me" || *n == "list_chats")
        .collect();
    assert_eq!(names, expected);
    assert_eq!(server.unimplemented_tools().len(), 170);
}
