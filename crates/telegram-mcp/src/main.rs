//! `telegram-mcp` binary: MCP server and CLI entry point.
//!
//! Reads the server-shell settings (CLI flags and environment, see
//! [`tg_mcp::settings`]), sets up logging on stderr and serves MCP over the
//! selected transport until the client disconnects or SIGINT/SIGTERM.

use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tg_mcp::{
    Catalog, LogFormat, ServerOptions, Settings, SettingsError, TelegramMcpServer, ToolRegistry,
};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "usage: telegram-mcp [--transport {stdio,http,sse}] [--host HOST] [--port PORT] [allowed_roots ...]";

/// Shared state handed to tool handlers. The Telegram client runtime will
/// live here; until it is wired in, no tool has a handler and every call
/// answers "not implemented".
struct AppState;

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
    let registry = ToolRegistry::<AppState>::new();
    let options = ServerOptions {
        tool_timeout: settings.tool_timeout,
        ..ServerOptions::default()
    };
    let server = match TelegramMcpServer::new(catalog, registry, Arc::new(AppState), options) {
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
    match tg_mcp::transport::serve(server, &settings, shutdown).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "server stopped with an error");
            report(&format!("Error: {e}"));
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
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
