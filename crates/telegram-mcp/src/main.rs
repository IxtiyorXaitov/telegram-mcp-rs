//! `telegram-mcp` binary: MCP server and CLI entry point.
//!
//! Reads the server-shell settings (CLI flags and environment, see
//! [`tg_mcp::settings`]; the per-user settings file and then `.env` in the working directory
//! fill in what the environment leaves unset), sets up logging on stderr and serves MCP over the
//! selected transport until the client disconnects or SIGINT/SIGTERM.

use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tg_mcp::{
    Catalog, LogFormat, ServerOptions, Settings, SettingsError, TelegramMcpServer, ToolRegistry,
};
use tg_tools::{App, runtime};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

mod dotenv;
mod exposure;
mod keychain;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "usage: telegram-mcp [--version] [--transport {stdio,http,sse}] [--host HOST] [--port PORT] [allowed_roots ...]";

/// Whether the command line asks for the version (`--version` or `-V` before any `--`).
fn wants_version(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    args.into_iter()
        .take_while(|a| a != "--")
        .any(|a| a == "--version" || a == "-V")
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Settings this build accepts but cannot honour; refused before anything connects so they do
/// not fail later, one tool call at a time.
fn unsupported_settings(get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    if get("TELEGRAM_STORE_PASSPHRASE").is_some_and(|v| !v.trim().is_empty()) {
        return Err(
            "Error: TELEGRAM_STORE_PASSPHRASE is not supported by this build. Remove it and set \
             TELEGRAM_STORE_KEY_FILE to a key file instead (it is created on first use)."
                .to_owned(),
        );
    }
    Ok(())
}

/// Connects the Telegram accounts the environment names.
async fn start_accounts() -> Result<App, String> {
    // Secrets the keychain did not give in time at start-up (see `dotenv`): their accounts are
    // listed as not connected, with the fix.
    let waiting = tg_core::secrets::waiting(env);
    let creds = runtime::credentials_or_waiting(env, &waiting).map_err(|e| e.to_string())?;
    let vars: Vec<(String, String)> = std::env::vars().collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    let project_root = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| cwd.clone());
    let found = runtime::discover_accounts(
        &vars,
        |name| runtime::resolve_session_path(name, &project_root, &cwd),
        |pool| {
            let locks = tg_tools::singleton::default_lock_dir(env);
            let root = locks.parent().unwrap_or(&locks);
            let idx = tg_tools::singleton::claim_pool_slot(pool, root)
                .map_err(runtime::RuntimeError::Start)?;
            report(&format!(
                "Using Telegram session slot {}/{}.",
                idx + 1,
                pool.len()
            ));
            Ok(idx)
        },
    );
    let specs = runtime::with_keychain_waiting(found, &waiting).map_err(|e| e.to_string())?;
    let accounts = runtime::start(specs, &creds, env, Arc::new(report))
        .await
        .map_err(|e| e.to_string())?;
    Ok(App::from_env(accounts, env))
}

/// Writes a line to stderr. stdout belongs to the MCP protocol on stdio.
fn report(message: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{message}");
}

fn init_logging(format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    // A second subscriber can only be installed by embedding code; the
    // first one wins and that is fine.
    let _ = match format {
        LogFormat::Json => builder.json().try_init(),
        LogFormat::Pretty => builder
            .with_ansi(std::io::stderr().is_terminal())
            .try_init(),
    };
}

/// Cancels `shutdown` on SIGINT or SIGTERM.
async fn watch_signals(shutdown: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot listen for SIGTERM");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    tracing::info!("shutdown requested");
    shutdown.cancel();
}

async fn run(settings: Settings) -> ExitCode {
    let catalog = match Catalog::embedded() {
        Ok(catalog) => catalog,
        Err(e) => {
            report(&format!("Error: {e}"));
            return ExitCode::FAILURE;
        }
    };
    // A bad TELEGRAM_EXPOSED_TOOLS fails at start-up: a typo must not change the tool surface.
    let exposed_tools =
        match exposure::exposed_tools(&catalog, env("TELEGRAM_EXPOSED_TOOLS").as_deref()) {
            Ok(exposed) => exposed,
            Err(e) => {
                report(&format!("Error: {e}"));
                return ExitCode::FAILURE;
            }
        };
    if let Err(e) = unsupported_settings(env) {
        report(&e);
        return ExitCode::FAILURE;
    }
    // A bad transcription toggle fails at start-up.
    if let Err(e) = tg_tools::tools::transcription::validate_config() {
        report(&format!("Error: {e}"));
        return ExitCode::FAILURE;
    }
    // A bad TELEGRAM_SESSION_LOCK fails before any account connects.
    if let Err(e) = tg_tools::singleton::lock_shared(env) {
        report(&e);
        return ExitCode::FAILURE;
    }
    let app = match start_accounts().await {
        Ok(app) => app,
        Err(e) => {
            report(&e);
            return ExitCode::FAILURE;
        }
    };
    let app = Arc::new(app);
    let accounts_app = Arc::clone(&app);
    tg_tools::tools::events::install(&app);
    let mut registry = ToolRegistry::<App>::new();
    if let Err(e) = tg_tools::tools::register(&mut registry) {
        report(&format!("Error: {e}"));
        return ExitCode::FAILURE;
    }
    let options = ServerOptions {
        tool_timeout: settings.tool_timeout,
        exposed_tools,
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        ..ServerOptions::default()
    };
    let server = match TelegramMcpServer::new(
        catalog,
        tg_tools::app::with_call_scope(&registry),
        app,
        options,
    ) {
        Ok(server) => server,
        Err(e) => {
            report(&format!("Error: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let missing = server.unimplemented_tools().len();
    if missing > 0 {
        tracing::warn!(
            "{missing} of {} tools have no implementation yet and will return an error",
            server.catalog().len()
        );
    }

    let shutdown = CancellationToken::new();
    tokio::spawn(watch_signals(shutdown.clone()));
    let outcome = tg_mcp::transport::serve_with_routes(
        server,
        &settings,
        tg_tools::media_links::router(),
        shutdown,
    )
    .await;
    // Disconnect every client, then release the session locks.
    accounts_app.accounts.close().await;
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "server stopped with an error");
            report(&format!("Error: {e}"));
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    // Not a server: the setup page stores secrets through this binary (see `keychain`).
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == tg_core::secrets::HELPER_FLAG)
    {
        return keychain::helper();
    }
    // No MCP session exists yet, so stdout is free for this one line; nothing else is read.
    if wants_version(std::env::args_os().skip(1)) {
        let mut out = std::io::stdout().lock();
        return match writeln!(out, "telegram-mcp {}", env!("CARGO_PKG_VERSION")) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    // Before anything reads the environment.
    if let Some(code) = dotenv::apply() {
        return code;
    }
    let settings = match Settings::from_process() {
        Ok(settings) => settings,
        Err(e) => {
            if matches!(e, SettingsError::Usage(_)) {
                report(USAGE);
            }
            report(&e.to_string());
            return ExitCode::from(e.exit_code());
        }
    };
    init_logging(settings.log_format);

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            report(&format!("Error: cannot start the async runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run(settings));
    // Reads from stdin block a worker thread and cannot be interrupted, so
    // do not wait for them on the way out.
    runtime.shutdown_timeout(Duration::from_millis(500));
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passphrase_is_refused() {
        let with = |v: &'static str| {
            move |k: &str| (k == "TELEGRAM_STORE_PASSPHRASE").then(|| v.to_owned())
        };
        let err = unsupported_settings(with("secret")).unwrap_err();
        assert!(err.contains("TELEGRAM_STORE_KEY_FILE"), "{err}");
        assert!(unsupported_settings(with(" ")).is_ok());
        assert!(unsupported_settings(|_| None).is_ok());
    }

    #[test]
    fn version_flag() {
        let args = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert!(wants_version(args(&["--version"])));
        assert!(wants_version(args(&["--transport", "http", "-V"])));
        assert!(!wants_version(args(&[])));
        assert!(!wants_version(args(&["--", "--version"])));
        assert!(!wants_version(args(&["--verbose", "/data"])));
    }
}
