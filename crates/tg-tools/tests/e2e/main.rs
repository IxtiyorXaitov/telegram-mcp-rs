//! End-to-end tool tests: every call goes through the real registry against a scripted Telegram
//! server, and checks both the request that reached Telegram and the reply.
//!
//! Tools read settings from the process environment and write audit logs and downloads under
//! the user's folders, so the tests run in a child process whose environment points at a
//! temporary home (the `sandbox` test). They are marked ignored so a plain run never starts
//! them outside it; `E2E_FILTER=name` narrows the child run and shows its output.

#![allow(
    missing_docs,
    unreachable_pub,
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::needless_pass_by_value
)]

mod harness;

mod admin;
mod media;
mod messages;
mod other;
mod policy;

use std::process::Command;

#[test]
fn sandbox() {
    if std::env::var_os(harness::SANDBOX).is_some() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = |name: &str| {
        let p = tmp.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    };
    let home = dir("home");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.env_clear()
        .env(harness::SANDBOX, "1")
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", dir("appdata"))
        .env("LOCALAPPDATA", dir("localappdata"))
        .env("XDG_CONFIG_HOME", dir("config"))
        .env("XDG_STATE_HOME", dir("state"))
        .env("XDG_CACHE_HOME", dir("cache"))
        .env("XDG_DATA_HOME", dir("data"))
        .env("TMPDIR", dir("tmp"))
        .env("TEMP", dir("tmp"))
        .env("TMP", dir("tmp"))
        .env("TELEGRAM_AUDIT_LOG", tmp.path().join("audit.jsonl"))
        .env("TELEGRAM_ALLOWED_ROOTS", dir("files"))
        .env("RUST_BACKTRACE", "1")
        .args(["--include-ignored", "--skip", "sandbox"]);
    if let Some(filter) = std::env::var_os("E2E_FILTER") {
        cmd.arg(filter).arg("--nocapture");
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tool tests failed:\n{stdout}\n{stderr}"
    );
    let summary = stdout
        .lines()
        .rfind(|l| l.starts_with("test result"))
        .unwrap_or_default();
    if std::env::var_os("E2E_FILTER").is_some() {
        eprintln!("{stdout}\n{stderr}");
    }
    eprintln!("tool tests: {summary}");
}
