//! MCP clients the setup page can connect: it adds a `telegram` server entry to their
//! configuration file, or runs their own `mcp add` command.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value, json};

use super::Failure;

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

/// Runs `program args` with a time limit; returns the exit status and the error output.
async fn run(program: &Path, args: &[&str]) -> Result<(bool, String), String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(out)) => {
            let mut err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if err.is_empty() {
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .clone_into(&mut err);
            }
            Ok((out.status.success(), err))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("it did not finish within 30 seconds".to_owned()),
    }
}

fn read_json(path: &Path) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Some(Value::Object(Map::new()))),
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{} is not valid JSON ({e}); fix it first", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read: {e}", path.display())),
    }
}

impl Target {
    /// The client as shown on the page.
    pub(crate) async fn view(&self) -> View {
        let (detected, connected, location) = match &self.how {
            How::Json { path, key, .. } => {
                let detected = path.parent().is_some_and(Path::is_dir);
                let connected = matches!(read_json(path), Ok(Some(v)) if v.get(key).and_then(|s| s.get(ENTRY)).is_some());
                (detected, connected, path.display().to_string())
            }
            How::Command {
                program, search, ..
            } => match find_program(program, search.as_deref()) {
                Some(found) => {
                    let connected =
                        matches!(run(&found, &["mcp", "get", ENTRY]).await, Ok((true, _)));
                    (true, connected, format!("{program} mcp add"))
                }
                None => (false, false, format!("{program} mcp add")),
            },
        };
        View {
            id: self.id,
            name: self.name,
            detected,
            connected,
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
                let mut doc = read_json(path)
                    .map_err(Failure::bad)?
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let root = doc.as_object_mut().ok_or_else(|| {
                    Failure::bad(format!("{} does not hold a JSON object", path.display()))
                })?;
                let servers = root
                    .entry((*key).to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                let servers = servers.as_object_mut().ok_or_else(|| {
                    Failure::bad(format!("\"{key}\" in {} is not an object", path.display()))
                })?;
                servers.insert(ENTRY.to_owned(), entry(server, env, *typed));
                if path.exists() {
                    let mut backup = path.as_os_str().to_owned();
                    backup.push(".bak");
                    std::fs::copy(path, PathBuf::from(backup)).map_err(|e| {
                        Failure::bad(format!(
                            "No backup of {} could be made: {e}",
                            path.display()
                        ))
                    })?;
                } else if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| {
                        Failure::bad(format!("{} cannot be created: {e}", dir.display()))
                    })?;
                }
                let mut text = serde_json::to_string_pretty(&doc).unwrap_or_default();
                text.push('\n');
                std::fs::write(path, text).map_err(|e| {
                    Failure::bad(format!("{} cannot be written: {e}", path.display()))
                })?;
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

    /// The client id.
    pub(crate) const fn id(&self) -> &'static str {
        self.id
    }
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

    #[tokio::test]
    async fn json_clients_keep_other_servers() {
        let dir = std::env::temp_dir().join(format!("clients-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap_or_default();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"theme": "dark", "mcpServers": {"other": {"command": "x"}}}"#,
        )
        .unwrap_or_default();
        let target = Target {
            id: "t",
            name: "T",
            how: How::Json {
                path: path.clone(),
                key: "mcpServers",
                typed: false,
            },
            after: "",
        };
        assert!(!target.view().await.connected);
        assert!(
            target
                .connect(Path::new("/bin/telegram-mcp"), &[])
                .await
                .is_ok()
        );
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_default())
            .unwrap_or_default();
        assert_eq!(doc["theme"], "dark");
        assert_eq!(doc["mcpServers"]["other"]["command"], "x");
        assert_eq!(
            doc["mcpServers"]["telegram"]["command"],
            "/bin/telegram-mcp"
        );
        assert!(target.view().await.connected);
        assert!(dir.join("config.json.bak").exists());
        std::fs::write(&path, "{broken").unwrap_or_default();
        assert!(target.connect(Path::new("/x"), &[]).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
