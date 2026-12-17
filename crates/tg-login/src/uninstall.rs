//! `--uninstall`: removes what telegram-mcp set up on this computer, and nothing else.
//!
//! That is the `telegram` entry in each AI app, when it starts `telegram-mcp` (another
//! program's entry of that name stays), the keychain items the settings file names, and the
//! settings file itself. The programs cannot delete themselves while they run, and folders
//! with logs or caches may be worth keeping, so those are listed for the user to delete.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tg_core::envfile;
use tg_core::secrets::{self, Op, Outcome, SecretStore};

use crate::web::clients::{self, Target};
use crate::web::config_file::{self, Owner};
use crate::{keychain, server_binary, term};

/// Variables of the settings file whose values are in the keychain.
fn keychain_vars(vars: &BTreeMap<String, String>) -> Vec<String> {
    vars.iter()
        .filter(|(k, v)| secrets::is_secret(k) && secrets::is_marker(v))
        .map(|(k, _)| k.clone())
        .collect()
}

/// Deletes the keychain items of `vars`; returns each variable with the failure, if any.
fn delete_items(
    store: &dyn SecretStore,
    settings: &Path,
    vars: &[String],
) -> Vec<(String, Option<String>)> {
    let ops: Vec<Op> = vars
        .iter()
        .map(|v| Op::Delete {
            account: secrets::account(settings, v),
        })
        .collect();
    let outcomes = store.apply(&ops);
    vars.iter()
        .enumerate()
        .map(|(i, var)| {
            let failure = match outcomes.get(i) {
                Some(Outcome::Value(_)) => None,
                Some(Outcome::Error(e)) => Some(e.clone()),
                None => Some("the keychain gave no answer".to_owned()),
            };
            (var.clone(), failure)
        })
        .collect()
}

/// Deletes the settings file, a temporary copy the page may have left, and its folder when
/// that is telegram-mcp's own and now empty. Returns what was deleted.
fn delete_settings(path: &Path) -> Result<Vec<PathBuf>, String> {
    let mut deleted = Vec::new();
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    for file in [path.to_path_buf(), PathBuf::from(tmp)] {
        match std::fs::remove_file(&file) {
            Ok(()) => deleted.push(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} cannot be deleted: {e}", file.display())),
        }
    }
    if let Some(dir) = path.parent()
        && dir.file_name().is_some_and(|n| n == "telegram-mcp")
        && std::fs::remove_dir(dir).is_ok()
    {
        deleted.push(dir.to_path_buf());
    }
    Ok(deleted)
}

/// What is left for the user to delete: the programs, and the folders and files telegram-mcp
/// may have written, those that exist.
fn leftovers(
    get: impl Fn(&str) -> Option<String>,
    vars: &BTreeMap<String, String>,
    apps: &[Target],
    programs: &[PathBuf],
) -> Vec<PathBuf> {
    let set = |k: &str| get(k).filter(|v| !v.trim().is_empty()).map(PathBuf::from);
    let home = set("HOME").or_else(|| set("USERPROFILE"));
    let mut out: Vec<PathBuf> = programs.to_vec();
    let mut folders: Vec<PathBuf> = Vec::new();
    if let Some(home) = &home {
        folders.push(
            set("XDG_STATE_HOME")
                .unwrap_or_else(|| home.join(".local").join("state"))
                .join("telegram-mcp"),
        );
        folders.push(home.join(".local").join("state").join("telegram-mcp"));
        if cfg!(target_os = "macos") {
            folders.push(home.join("Library").join("Caches").join("telegram-mcp"));
        } else if !cfg!(windows) {
            folders.push(
                set("XDG_CACHE_HOME")
                    .unwrap_or_else(|| home.join(".cache"))
                    .join("telegram-mcp"),
            );
        }
    }
    if cfg!(windows)
        && let Some(local) = set("LOCALAPPDATA")
    {
        folders.push(local.join("telegram-mcp"));
    }
    out.extend(folders);
    // Files named in the settings: the session stores and their key.
    for (k, v) in vars {
        let v = v.trim();
        if v.is_empty() || v == ":memory:" {
            continue;
        }
        if k == "TELEGRAM_STORE_KEY_FILE" {
            out.push(PathBuf::from(v));
        } else if k.starts_with("TELEGRAM_SESSION_NAME") {
            out.push(PathBuf::from(format!("{v}.redb")));
        }
    }
    out.extend(
        apps.iter()
            .filter_map(Target::file)
            .map(config_file::backup_path),
    );
    let mut seen = Vec::new();
    out.retain(|p| {
        let fresh = p.exists() && !seen.contains(p);
        if fresh {
            seen.push(p.clone());
        }
        fresh
    });
    out
}

/// The apps whose `telegram` entry starts telegram-mcp.
async fn our_apps(targets: Vec<Target>) -> Vec<Target> {
    let mut ours = Vec::new();
    for t in targets {
        if t.owner().await == Some(Owner::Ours) {
            ours.push(t);
        }
    }
    ours
}

/// Runs `--uninstall`.
pub(crate) fn run(yes: bool) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            println!("Error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let get = |k: &str| std::env::var(k).ok();
    let settings = envfile::user_path(get).filter(|p| p.is_file());
    let store = keychain::Helper::new(server_binary());
    let programs: Vec<PathBuf> = std::env::current_exe()
        .ok()
        .into_iter()
        .chain([server_binary()])
        .collect();
    runtime.block_on(uninstall(
        yes,
        settings.as_deref(),
        clients::targets(|k: &str| std::env::var_os(k)),
        &store,
        &programs,
        &mut |prompt| term::input(prompt).ok(),
    ))
}

async fn uninstall(
    yes: bool,
    settings: Option<&Path>,
    targets: Vec<Target>,
    store: &dyn SecretStore,
    programs: &[PathBuf],
    ask: &mut dyn FnMut(&str) -> Option<String>,
) -> ExitCode {
    let vars = settings
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map_or_else(BTreeMap::new, |t| envfile::parse(&t));
    let all_apps = targets.clone();
    let apps = our_apps(targets).await;
    let items = keychain_vars(&vars);

    if apps.is_empty() && settings.is_none() {
        println!("telegram-mcp is not connected to any AI app here and has no settings file.");
    } else {
        println!("This removes:");
        for app in &apps {
            println!("  - the telegram entry in {}", app.name());
        }
        if !items.is_empty() {
            println!("  - {} keychain item(s): {}", items.len(), items.join(", "));
        }
        if let Some(path) = settings {
            println!("  - the settings file {}", path.display());
        }
        println!(
            "Your Telegram sessions stay active until you end them in Telegram (Settings, \
             Devices). To log them out first, remove the accounts on the setup page \
             (telegram-mcp-login --web)."
        );
        if !yes {
            let answer = ask("Remove these? [y/N] ").unwrap_or_default();
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                println!("Nothing was removed.");
                return ExitCode::FAILURE;
            }
        }
    }

    let mut failed = false;
    for app in &apps {
        match app.disconnect().await {
            Ok(_) => println!("Removed the telegram entry from {}.", app.name()),
            Err(e) => {
                failed = true;
                println!("Could not change {}: {}", app.name(), e.message);
            }
        }
    }
    if let Some(path) = settings {
        for (var, failure) in delete_items(store, path, &items) {
            match failure {
                None => println!("Deleted the keychain item for {var}."),
                Some(e) => {
                    failed = true;
                    println!(
                        "Could not delete the keychain item for {var} ({e}). Delete it by hand: \
                         service {}, account {}.",
                        secrets::service(|k| std::env::var(k).ok()),
                        secrets::account(path, &var)
                    );
                }
            }
        }
        match delete_settings(path) {
            Ok(deleted) => {
                for p in deleted {
                    println!("Deleted {}.", p.display());
                }
            }
            Err(e) => {
                failed = true;
                println!("{e}");
            }
        }
    }

    let left = leftovers(|k| std::env::var(k).ok(), &vars, &all_apps, programs);
    if !left.is_empty() {
        println!("\nDelete these by hand if you no longer need them:");
        for p in &left {
            println!("  {}", p.display());
        }
        println!(
            "The programs cannot delete themselves while they run. The folders hold logs, \
             saved chat names and caches; the .bak files are copies of your apps' settings from \
             before telegram-mcp first changed them."
        );
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// A keychain that holds items in memory.
    #[derive(Default)]
    struct Memory(Mutex<BTreeMap<String, String>>);

    impl SecretStore for Memory {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            let mut items = self.0.lock().unwrap();
            ops.iter()
                .map(|op| {
                    if let Op::Delete { account } = op {
                        items.remove(account);
                    }
                    Outcome::Value(None)
                })
                .collect()
        }
    }

    #[test]
    fn only_marked_secrets_have_items() {
        let vars = envfile::parse(
            "TELEGRAM_API_ID=1\nTELEGRAM_API_HASH=@keychain\nTELEGRAM_SESSION_STRING_WORK=@keychain\n\
             TELEGRAM_SESSION_STRING=plain\nTELEGRAM_ALLOWED_ROOTS=@keychain\n",
        );
        assert_eq!(
            keychain_vars(&vars),
            ["TELEGRAM_API_HASH", "TELEGRAM_SESSION_STRING_WORK"]
        );
    }

    #[tokio::test]
    async fn uninstall_removes_only_what_telegram_mcp_set_up() {
        let dir = tempfile::tempdir().unwrap();
        let settings_dir = dir.path().join("config").join("telegram-mcp");
        std::fs::create_dir_all(&settings_dir).unwrap();
        let settings = settings_dir.join(".env");
        std::fs::write(
            &settings,
            "TELEGRAM_API_ID=1\nTELEGRAM_API_HASH=@keychain\nTELEGRAM_SESSION_STRING=@keychain\n",
        )
        .unwrap();
        let store = Memory::default();
        for var in ["TELEGRAM_API_HASH", "TELEGRAM_SESSION_STRING"] {
            store
                .0
                .lock()
                .unwrap()
                .insert(secrets::account(&settings, var), "secret".to_owned());
        }
        // An item of another settings file stays.
        let other = secrets::account(Path::new("/elsewhere/.env"), "TELEGRAM_API_HASH");
        store
            .0
            .lock()
            .unwrap()
            .insert(other.clone(), "x".to_owned());

        let ours = dir.path().join("ours.json");
        std::fs::write(
            &ours,
            "{\n  // keep me\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"},\n    \"telegram\": {\"command\": \"/bin/telegram-mcp\"}\n  }\n}\n",
        )
        .unwrap();
        let theirs = dir.path().join("theirs.json");
        let foreign = r#"{"mcpServers": {"telegram": {"command": "npx"}}}"#;
        std::fs::write(&theirs, foreign).unwrap();
        let targets = vec![Target::json_file(&ours), Target::json_file(&theirs)];

        // Declining leaves everything.
        let mut no = |_: &str| Some("n".to_owned());
        let code = uninstall(
            false,
            Some(&settings),
            targets.clone(),
            &store,
            &[],
            &mut no,
        )
        .await;
        assert_eq!(code, ExitCode::FAILURE);
        assert!(settings.exists());
        assert_eq!(store.0.lock().unwrap().len(), 3);

        let mut asked = false;
        let mut yes = |_: &str| {
            asked = true;
            Some("y".to_owned())
        };
        let code = uninstall(false, Some(&settings), targets, &store, &[], &mut yes).await;
        assert!(asked);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!settings.exists());
        assert!(!settings_dir.exists());
        assert!(dir.path().join("config").exists());
        assert_eq!(store.0.lock().unwrap().keys().collect::<Vec<_>>(), [&other]);
        let text = std::fs::read_to_string(&ours).unwrap();
        assert!(text.contains("// keep me") && text.contains("\"other\""));
        assert!(!text.contains("telegram-mcp"));
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), foreign);
    }

    #[test]
    fn leftovers_are_listed_when_they_exist() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let state = home.join(".local").join("state").join("telegram-mcp");
        std::fs::create_dir_all(&state).unwrap();
        let key = home.join("store.key");
        std::fs::write(&key, "k").unwrap();
        let program = home.join("telegram-mcp");
        std::fs::write(&program, "").unwrap();
        let app = home.join("app.json");
        std::fs::write(config_file::backup_path(&app), "{}").unwrap();
        let vars = envfile::parse(&format!(
            "TELEGRAM_STORE_KEY_FILE={}\nTELEGRAM_SESSION_NAME=:memory:\n",
            key.display()
        ));
        let home_s = home.display().to_string();
        let get = |k: &str| (k == "HOME").then(|| home_s.clone());
        let left = leftovers(
            get,
            &vars,
            &[Target::json_file(&app)],
            &[program.clone(), home.join("missing")],
        );
        assert_eq!(left, [program, state, key, config_file::backup_path(&app)]);
    }
}
