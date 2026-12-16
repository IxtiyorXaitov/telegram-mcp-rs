//! `telegram-mcp --version` prints the version and exits without reading any settings.

use std::process::Command;

#[test]
fn version_flag_prints_and_exits() {
    for flag in ["--version", "-V"] {
        let out = Command::new(env!("CARGO_BIN_EXE_telegram-mcp"))
            .arg(flag)
            // Settings that would stop start-up: --version must not read them.
            .env("MCP_TRANSPORT", "bogus")
            .env("TELEGRAM_EXPOSED_TOOLS", "bogus")
            .env_remove("TELEGRAM_API_ID")
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("telegram-mcp {}\n", env!("CARGO_PKG_VERSION"))
        );
        assert!(out.stderr.is_empty(), "{flag}: {out:?}");
    }
}
