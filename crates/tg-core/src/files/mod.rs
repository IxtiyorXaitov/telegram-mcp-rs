//! File-root security for file-path tools, plus the start-up switches that shape the tool
//! surface (`TELEGRAM_EXPOSED_TOOLS`, `TELEGRAM_FILE_EXTENSIONS`, the tool timeout).
//!
//! Tools that read or write local files only touch paths inside the allowed roots: server
//! roots from the command line and `TELEGRAM_ALLOWED_ROOTS`, or the client's MCP Roots, which
//! replace them. The decision logic is pure; the few filesystem calls (strict resolution,
//! `mkdir -p`, readability) run in a fixed order, so a path that fails several checks always
//! gets the same refusal.

mod exposure;
mod extensions;
mod paths;
mod roots;

pub use exposure::{
    ExposedToolsBase, ExposedToolsMode, ExposedToolsResult, TOOL_TIMEOUT_SECONDS_DEFAULT,
    ToolExposure, apply_exposed_tools_mode, exposed_tools_excluded_notice,
    exposed_tools_hidden_notice, parse_exposed_tools_mode, tool_timeout_message,
    tool_timeout_seconds,
};
pub use extensions::{
    DEFAULT_EXTENSION_ALLOWLISTS, ExtensionAllowlists, ExtensionOverrides, MAX_FILE_BYTES,
    apply_file_extension_overrides, max_file_bytes, parse_file_extension_overrides,
};
pub use paths::{
    DISALLOWED_PATH_PATTERNS, canonicalize, first_resolution_root, forbidden_path_pattern_error,
    numbered_path, path_is_within_any_root, path_is_within_root, path_name, path_suffix,
    resolve_lenient, resolve_readable_file_path, resolve_writable_file_path,
};
pub use roots::{
    DEFAULT_DOWNLOAD_SUBDIR, EffectiveRoots, ROOTS_REQUEST_TIMEOUT_DEFAULT,
    ROOTS_UNSUPPORTED_ERROR_CODE, RootUriError, RootsConfig, RootsOutcome, RootsStatus,
    coerce_root_uri_to_path, configure_server_roots, decide_effective_roots, dedupe_paths,
    ensure_allowed_roots, is_roots_unsupported_error, parse_allowed_roots_env, parse_bool_env,
    recover_bare_root_paths, root_uri_path, roots_error_message, roots_request_timeout,
    server_roots_fallback_enabled, server_roots_only_enabled,
};

/// A configuration value that must stop start-up. The display text is the message printed
/// before the process exits.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// `TELEGRAM_EXPOSED_TOOLS` is malformed or names unknown tools.
    #[error("{0}")]
    ExposedTools(String),
    /// `TELEGRAM_FILE_EXTENSIONS` is malformed or names unknown tools.
    #[error("{0}")]
    FileExtensions(String),
    /// A server root could not be created or resolved.
    #[error("Allowed root does not exist: {0}")]
    AllowedRootMissing(String),
}

#[cfg(test)]
mod golden {
    //! Fixed golden tables used as test data.

    use serde_json::Value;

    pub(super) fn load() -> Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/files_golden.json"
        );
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }
}
