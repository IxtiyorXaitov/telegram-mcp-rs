//! MCP clients the setup page can connect: it adds a `telegram` server entry to their
//! configuration file, or runs their own `mcp add` command.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jsonc_parser::cst::CstInputValue;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::Failure;
use super::config_file::{self, Owner};

/// Name of the server entry in client configurations.
const ENTRY: &str = "telegram";

/// How a client is configured.
#[derive(Debug, Clone)]
enum How {
    /// A JSON file with servers under `key`; `typed` entries carry `"type": "stdio"`.
    Json {
        path: PathBuf,
        key: &'static str,
        typed: bool,
    },
    /// The client's command line: `<program> mcp add ...`.
    Command {
        program: &'static str,
        add: &'static [&'static str],
        remove: &'static [&'static str],
        /// `PATH` to find the program in.
        search: Option<OsString>,
    },
}

/// A client the page knows about.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    id: &'static str,
    name: &'static str,
    how: How,
    /// Shown after connecting.
    after: &'static str,
}

/// A client as the page shows it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct View {
    id: &'static str,
    name: &'static str,
    /// The client seems to be installed.
    detected: bool,
    /// It already has a `telegram` entry.
    connected: bool,
    /// That entry starts `telegram-mcp`, so the page may remove it.
    ours: bool,
    /// The file or command used.
    location: String,
}

fn home(get: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    get("HOME")
        .or_else(|| get("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Per-user application data: `~/Library/Application Support`, `%APPDATA%` or `~/.config`.
fn app_data(get: &impl Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else if cfg!(windows) {
        get("APPDATA").map_or_else(|| home.join("AppData").join("Roaming"), PathBuf::from)
    } else {
        get("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map_or_else(|| home.join(".config"), PathBuf::from)
    }
}

/// The clients, for the environment read by `get`.
pub(crate) fn targets(get: impl Fn(&str) -> Option<OsString>) -> Vec<Target> {
    let text = |k: &str| get(k).and_then(|v| v.into_string().ok());
    let Some(home) = home(&text) else {
        return Vec::new();
    };
    let data = app_data(&text, &home);
    let search = get("PATH");
    vec![
        Target {
            id: "claude-desktop",
            name: "Claude Desktop",
            how: How::Json {
                path: data.join("Claude").join("claude_desktop_config.json"),
                key: "mcpServers",
                typed: false,
            },
            after: "Quit and reopen Claude Desktop to load it.",
        },
        Target {
            id: "claude-code",
            name: "Claude Code",
            how: How::Command {
                program: "claude",
                add: &["mcp", "add", "--scope", "user", ENTRY, "--"],
                remove: &["mcp", "remove", "--scope", "user", ENTRY],
                search: search.clone(),
            },
            after: "New Claude Code sessions can use it.",
        },
        Target {
            id: "cursor",
            name: "Cursor",
            how: How::Json {
                path: home.join(".cursor").join("mcp.json"),
                key: "mcpServers",
                typed: false,
            },
            after: "Cursor picks it up in its MCP settings.",
        },
        Target {
            id: "codex",
            name: "Codex",
            how: How::Command {
                program: "codex",
                add: &["mcp", "add", ENTRY, "--"],
                remove: &["mcp", "remove", ENTRY],
                search,
            },
            after: "New Codex sessions can use it.",
        },
        Target {
            id: "vscode",
            name: "VS Code",
            how: How::Json {
                path: data.join("Code").join("User").join("mcp.json"),
                key: "servers",
                typed: true,
            },
            after: "Start it from the MCP servers list in VS Code.",
        },
        Target {
            id: "windsurf",
            name: "Windsurf",
            how: How::Json {
                path: home
                    .join(".codeium")
                    .join("windsurf")
                    .join("mcp_config.json"),
                key: "mcpServers",
                typed: false,
            },
            after: "Refresh the MCP servers in Windsurf.",
        },
    ]
}

/// The program on `path` (the value of `PATH`), if any.
fn find_program(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    let exts: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    std::env::split_paths(&path).find_map(|dir| {
        exts.iter()
            .map(|ext| dir.join(format!("{name}{ext}")))
            .find(|p| p.is_file())
    })
}

/// Runs `program args` with a time limit; returns the exit status and the output, error
/// output first.
async fn run(program: &Path, args: &[&str]) -> Result<(bool, String), String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let text = String::from_utf8_lossy(&out.stdout);
            let both = format!("{}\n{}", err.trim(), text.trim());
            Ok((out.status.success(), both.trim().to_owned()))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("it did not finish within 30 seconds".to_owned()),
    }
}

/// Whether the output of `<program> mcp get telegram` describes our server.
fn names_our_server(output: &str) -> bool {
    output
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '[' | ']'))
        .any(config_file::is_our_command)
}

impl Target {
    /// Who owns the client's `telegram` entry, `None` without one.
    pub(crate) async fn owner(&self) -> Option<Owner> {
        match &self.how {
            How::Json { path, key, .. } => {
                let text = config_file::read(path).ok().flatten()?;
                config_file::entry_owner(&text, path, key, ENTRY)
                    .ok()
                    .flatten()
            }
            How::Command {
                program, search, ..
            } => {
                let found = find_program(program, search.as_deref())?;
                match run(&found, &["mcp", "get", ENTRY]).await {
                    Ok((true, out)) if names_our_server(&out) => Some(Owner::Ours),
                    Ok((true, _)) => Some(Owner::Other),
                    _ => None,
                }
            }
        }
    }

    /// The client as shown on the page.
    pub(crate) async fn view(&self) -> View {
        let (detected, location) = match &self.how {
            How::Json { path, .. } => (
                path.parent().is_some_and(Path::is_dir),
                path.display().to_string(),
            ),
            How::Command {
                program, search, ..
            } => (
                find_program(program, search.as_deref()).is_some(),
                format!("{program} mcp add"),
            ),
        };
        let owner = if detected { self.owner().await } else { None };
        View {
            id: self.id,
            name: self.name,
            detected,
            connected: owner.is_some(),
            ours: owner == Some(Owner::Ours),
            location,
        }
    }

    /// Adds (or replaces) the `telegram` entry; returns what to tell the user.
    pub(crate) async fn connect(
        &self,
        server: &Path,
        env: &[(String, String)],
    ) -> Result<String, Failure> {
        match &self.how {
            How::Json { path, key, typed } => {
                let path = path.clone();
                let key = *key;
                let value = cst_entry(server, env, *typed);
                let path_in = path.clone();
                tokio::task::spawn_blocking(move || {
                    let text = config_file::read(&path_in)?.unwrap_or_default();
                    let text = config_file::with_entry(&text, &path_in, key, ENTRY, Some(value))?;
                    config_file::write(&path_in, &text)
                })
                .await
                .map_err(|e| Failure::bad(e.to_string()))?
                .map_err(Failure::bad)?;
                Ok(format!("Added to {}. {}", path.display(), self.after))
            }
            How::Command {
                program,
                add,
                remove,
                search,
            } => {
                let found = find_program(program, search.as_deref()).ok_or_else(|| {
                    Failure::bad(format!("The {program} command was not found on PATH."))
                })?;
                // Replaces an older entry (another path, say).
                let _ = run(&found, remove).await;
                let server = server.display().to_string();
                let mut args: Vec<&str> = add.to_vec();
                let env_args: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                if !env_args.is_empty() {
                    // `--env` goes before the `--` that ends the options.
                    args.pop();
                    for e in &env_args {
                        args.push(if *program == "codex" { "--env" } else { "-e" });
                        args.push(e);
                    }
                    args.push("--");
                }
                args.push(&server);
                match run(&found, &args).await {
                    Ok((true, _)) => Ok(format!("Added with {program} mcp add. {}", self.after)),
                    Ok((false, err)) => {
                        Err(Failure::bad(format!("{program} mcp add failed: {err}")))
                    }
                    Err(e) => Err(Failure::bad(format!("{program} mcp add failed: {e}"))),
                }
            }
        }
    }

    /// Removes the `telegram` entry, only when it starts `telegram-mcp`; returns what to tell
    /// the user. Everything else in the configuration stays as it is.
    pub(crate) async fn disconnect(&self) -> Result<String, Failure> {
        match self.owner().await {
            None => return Ok(format!("{} has no telegram entry.", self.name)),
            Some(Owner::Other) => {
                return Err(Failure::conflict(format!(
                    "The telegram entry in {} starts another program, so it was left as it is.",
                    self.name
                )));
            }
            Some(Owner::Ours) => {}
        }
        match &self.how {
            How::Json { path, key, .. } => {
                let key = *key;
                let path_in = path.clone();
                tokio::task::spawn_blocking(move || {
                    let Some(text) = config_file::read(&path_in)? else {
                        return Ok(());
                    };
                    let text = config_file::with_entry(&text, &path_in, key, ENTRY, None)?;
                    config_file::write(&path_in, &text)
                })
                .await
                .map_err(|e| Failure::bad(e.to_string()))?
                .map_err(Failure::bad)?;
                Ok(format!(
                    "Removed from {}. Restart {} to let it go.",
                    path.display(),
                    self.name
                ))
            }
            How::Command {
                program,
                remove,
                search,
                ..
            } => {
                let found = find_program(program, search.as_deref()).ok_or_else(|| {
                    Failure::bad(format!("The {program} command was not found on PATH."))
                })?;
                match run(&found, remove).await {
                    Ok((true, _)) => Ok(format!("Removed with {program} mcp remove.")),
                    Ok((false, err)) => {
                        Err(Failure::bad(format!("{program} mcp remove failed: {err}")))
                    }
                    Err(e) => Err(Failure::bad(format!("{program} mcp remove failed: {e}"))),
                }
            }
        }
    }

    /// The client id.
    pub(crate) const fn id(&self) -> &'static str {
        self.id
    }

    /// The client's name.
    pub(crate) const fn name(&self) -> &'static str {
        self.name
    }

    /// The configuration file, for clients that have one.
    pub(crate) fn file(&self) -> Option<&Path> {
        match &self.how {
            How::Json { path, .. } => Some(path),
            How::Command { .. } => None,
        }
    }

    /// A client configured through the JSON file at `path`, for tests.
    #[cfg(test)]
    pub(crate) fn json_file(path: &Path) -> Self {
        Self {
            id: "t",
            name: "Test app",
            how: How::Json {
                path: path.to_path_buf(),
                key: "mcpServers",
                typed: false,
            },
            after: "",
        }
    }
}

/// [`entry`] in the form the configuration editor takes.
fn cst_entry(server: &Path, env: &[(String, String)], typed: bool) -> CstInputValue {
    let mut out = Vec::new();
    if typed {
        out.push(("type".to_owned(), CstInputValue::from("stdio")));
    }
    out.push((
        "command".to_owned(),
        CstInputValue::from(server.display().to_string()),
    ));
    if !env.is_empty() {
        let vars = env
            .iter()
            .map(|(k, v)| (k.clone(), CstInputValue::from(v.as_str())))
            .collect();
        out.push(("env".to_owned(), CstInputValue::Object(vars)));
    }
    CstInputValue::Object(out)
}

/// The server entry for a client configuration.
pub(crate) fn entry(server: &Path, env: &[(String, String)], typed: bool) -> Value {
    let mut out = Map::new();
    if typed {
        out.insert("type".into(), json!("stdio"));
    }
    out.insert("command".into(), json!(server.display().to_string()));
    if !env.is_empty() {
        let vars: Map<String, Value> = env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        out.insert("env".into(), Value::Object(vars));
    }
    Value::Object(out)
}

/// The configuration to paste into a client the page does not know.
pub(crate) fn snippet(server: &Path, env: &[(String, String)]) -> String {
    let doc = json!({ "mcpServers": { ENTRY: entry(server, env, false) } });
    serde_json::to_string_pretty(&doc).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_name_the_server_and_its_settings_file() {
        let env = vec![("TELEGRAM_MCP_ENV_FILE".to_owned(), "/s/.env".to_owned())];
        let v = entry(Path::new("/bin/telegram-mcp"), &env, true);
        assert_eq!(
            v,
            json!({"type": "stdio", "command": "/bin/telegram-mcp", "env": {"TELEGRAM_MCP_ENV_FILE": "/s/.env"}})
        );
        assert_eq!(entry(Path::new("/x"), &[], false), json!({"command": "/x"}));
    }

    #[test]
    fn the_editor_entry_matches_the_snippet_entry() {
        let env = vec![("TELEGRAM_MCP_ENV_FILE".to_owned(), "/s/.env".to_owned())];
        for typed in [false, true] {
            let text = config_file::with_entry(
                "",
                Path::new("c.json"),
                "k",
                ENTRY,
                Some(cst_entry(Path::new("/bin/telegram-mcp"), &env, typed)),
            )
            .unwrap();
            let doc: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                doc["k"][ENTRY],
                entry(Path::new("/bin/telegram-mcp"), &env, typed)
            );
        }
    }

    #[test]
    fn command_clients_report_our_server() {
        assert!(names_our_server(
            "telegram:\n  Scope: User\n  Command: /Users/a/.local/bin/telegram-mcp\n  Args:"
        ));
        assert!(names_our_server(
            "{\"command\":\"C:\\\\bin\\\\telegram-mcp.exe\",\"args\":[]}"
        ));
        assert!(!names_our_server(
            "telegram:\n  Command: npx\n  Args: telegram-mcp-server"
        ));
    }

    fn json_target(path: &Path) -> Target {
        Target {
            id: "t",
            name: "T",
            how: How::Json {
                path: path.to_path_buf(),
                key: "mcpServers",
                typed: false,
            },
            after: "",
        }
    }

    #[tokio::test]
    async fn json_clients_keep_other_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = "{\n  // mine\n  \"theme\": \"dark\",\n  \"mcpServers\": {\"other\": {\"command\": \"x\"},},\n}\n";
        std::fs::write(&path, original).unwrap();
        let target = json_target(&path);
        let view = target.view().await;
        assert!(view.detected && !view.connected);
        target
            .connect(Path::new("/bin/telegram-mcp"), &[])
            .await
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("// mine"));
        let view = target.view().await;
        assert!(view.connected && view.ours);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.json.bak")).unwrap(),
            original
        );
        // Connecting again keeps the first backup.
        target
            .connect(Path::new("/opt/telegram-mcp"), &[])
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.json.bak")).unwrap(),
            original
        );
        target.disconnect().await.unwrap();
        // The entry is gone; the rest is as written, only spread over lines.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  // mine\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"},\n  },\n}\n"
        );
        assert!(!target.view().await.connected);
        // Nothing to remove is fine.
        target.disconnect().await.unwrap();

        std::fs::write(&path, "{broken").unwrap();
        assert!(target.connect(Path::new("/x"), &[]).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
    }

    #[tokio::test]
    async fn another_programs_entry_is_never_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = r#"{"mcpServers": {"telegram": {"command": "npx", "args": ["tg"]}}}"#;
        std::fs::write(&path, original).unwrap();
        let target = json_target(&path);
        let view = target.view().await;
        assert!(view.connected && !view.ours);
        assert!(target.disconnect().await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}
