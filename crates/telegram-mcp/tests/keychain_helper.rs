//! Round trip through the real system credential store with `--keychain-helper`.
//!
//! Ignored by default: it writes to the login keychain (macOS) or Credential Manager (Windows).
//! Run it with `cargo test -p telegram-mcp --test keychain_helper -- --ignored`. It uses a
//! service of its own and deletes what it creates.

#![allow(missing_docs, clippy::unwrap_used)]

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

fn helper(request: &Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_telegram-mcp"))
        .arg("--keychain-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
#[ignore = "writes to the system credential store"]
fn items_round_trip() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let service = format!("telegram-mcp-test-{}-{nanos}", std::process::id());
    let account = "TELEGRAM_SESSION_STRING@/nonexistent/test.env";
    let secret = "1test-secret-value-with \\ and \" and #";
    let run = |ops: Value| helper(&json!({ "service": service, "ops": ops }))["results"].clone();

    let results = run(json!([
        { "op": "probe" },
        { "op": "get", "account": account },
        { "op": "set", "account": account, "value": secret },
        { "op": "get", "account": account },
        { "op": "set", "account": account, "value": "replaced" },
        { "op": "get", "account": account },
    ]));
    let cleanup = run(json!([
        { "op": "delete", "account": account },
        { "op": "get", "account": account },
        { "op": "delete", "account": account },
    ]));

    if cfg!(any(target_os = "macos", windows)) {
        assert_eq!(
            results,
            json!([
                { "value": null },
                { "value": null },
                { "value": null },
                { "value": secret },
                { "value": null },
                { "value": "replaced" },
            ])
        );
        assert_eq!(
            cleanup,
            json!([{ "value": null }, { "value": null }, { "value": null }])
        );
    } else {
        assert!(
            results
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["error"].is_string())
        );
    }
}
