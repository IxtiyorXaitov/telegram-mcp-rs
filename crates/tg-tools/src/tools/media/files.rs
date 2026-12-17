//! Allowed roots and file-path checks for the file tools.
//!
//! The server roots and the extension allowlists are read once from the process arguments and
//! environment; every file tool goes through these helpers.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use tg_core::files::{
    EffectiveRoots, ExtensionAllowlists, RootsConfig, RootsOutcome, apply_file_extension_overrides,
    configure_server_roots, decide_effective_roots, is_roots_unsupported_error,
    parse_file_extension_overrides, recover_bare_root_paths, resolve_readable_file_path,
    resolve_writable_file_path, roots_request_timeout, server_roots_fallback_enabled,
    server_roots_only_enabled,
};
use tg_mcp::ToolContext;

use crate::app::App;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Server roots: command-line roots, then `TELEGRAM_ALLOWED_ROOTS`, created and resolved.
pub(crate) fn server_roots() -> &'static Vec<PathBuf> {
    static ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let raw = tg_mcp::Settings::from_process().map_or_else(
            |_| tg_core::files::parse_allowed_roots_env(env("TELEGRAM_ALLOWED_ROOTS").as_deref()),
            |s| s.allowed_roots,
        );
        let home = tg_core::userdirs::home_dir(env);
        configure_server_roots(&raw, None, home.as_deref()).unwrap_or_default()
    })
}

/// The extension allowlists: defaults merged with `TELEGRAM_FILE_EXTENSIONS`.
pub(crate) fn allowlists() -> &'static ExtensionAllowlists {
    static LISTS: OnceLock<ExtensionAllowlists> = OnceLock::new();
    LISTS.get_or_init(|| {
        let overrides = parse_file_extension_overrides(env("TELEGRAM_FILE_EXTENSIONS").as_deref())
            .unwrap_or_default();
        let names: Vec<String> = overrides.keys().cloned().collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        apply_file_extension_overrides(overrides, &names).unwrap_or_default()
    })
}

fn roots_config() -> RootsConfig {
    RootsConfig {
        server_roots: server_roots().clone(),
        server_roots_only: server_roots_only_enabled(env("TELEGRAM_SERVER_ROOTS_ONLY").as_deref()),
        allow_server_fallback: server_roots_fallback_enabled(
            env("TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK").as_deref(),
        ),
        request_timeout: roots_request_timeout(env("TELEGRAM_ROOTS_TIMEOUT_SECONDS").as_deref()),
    }
}

/// The roots file tools may use: the server roots, narrowed by the client's MCP roots when they
/// are requested and answered.
///
/// MCP Roots are deprecated in newer protocol revisions, but clients still answer them.
#[allow(deprecated)]
pub(crate) async fn effective_roots(ctx: &ToolContext<App>) -> EffectiveRoots {
    let config = roots_config();
    let Some(peer) = ctx.peer() else {
        return decide_effective_roots(&config, RootsOutcome::NoContext);
    };
    if !config.should_request_client_roots() {
        return decide_effective_roots(&config, RootsOutcome::Listed(Vec::new()));
    }
    let request = peer.list_roots();
    // A limit too large for a Duration (`inf`, `1e30`) waits forever, like zero does.
    let limit = config
        .request_timeout
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok());
    let answer = match limit {
        Some(limit) => match tokio::time::timeout(limit, request).await {
            Ok(a) => a,
            Err(_) => return decide_effective_roots(&config, RootsOutcome::Timeout),
        },
        None => request.await,
    };
    let outcome = match answer {
        Ok(listed) => {
            let uris: Vec<String> = listed.roots.into_iter().map(|r| r.uri).collect();
            let bare: Vec<String> = uris
                .iter()
                .filter(|u| !u.contains("://"))
                .cloned()
                .collect();
            if !uris.is_empty() && bare.len() == uris.len() {
                // Clients that send plain paths instead of file:// URIs.
                RootsOutcome::Failed {
                    recovered_paths: recover_bare_root_paths(&bare),
                    unsupported: false,
                }
            } else {
                RootsOutcome::Listed(uris)
            }
        }
        Err(e) => {
            let shown = format!("{e:?}");
            let code = shown.contains("-32601").then_some(-32601);
            RootsOutcome::Failed {
                recovered_paths: Vec::new(),
                unsupported: is_roots_unsupported_error(code, &e.to_string()),
            }
        }
    };
    decide_effective_roots(&config, outcome)
}

/// Checks a path a tool reads from against the allowed roots and extensions.
pub(crate) async fn readable(
    ctx: &ToolContext<App>,
    raw_path: &str,
    tool: &str,
) -> Result<PathBuf, String> {
    let roots = effective_roots(ctx).await;
    resolve_readable_file_path(raw_path, &roots, tool, allowlists())
        .inspect_err(|e| crate::app::record_error(e))
}

/// The path a tool writes to: the given path or the default file name under the download
/// directory, checked against the allowed roots.
pub(crate) async fn writable(
    ctx: &ToolContext<App>,
    raw_path: Option<&str>,
    default_filename: &str,
    tool: &str,
) -> Result<PathBuf, String> {
    let roots = effective_roots(ctx).await;
    let subdir = env("TELEGRAM_DOWNLOAD_SUBDIR");
    resolve_writable_file_path(
        raw_path,
        default_filename,
        &roots,
        tool,
        allowlists(),
        Some(
            subdir
                .as_deref()
                .unwrap_or(tg_core::files::DEFAULT_DOWNLOAD_SUBDIR),
        ),
    )
    .inspect_err(|e| crate::app::record_error(e))
}

/// The file size, 0 when it cannot be read.
pub(crate) fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}
