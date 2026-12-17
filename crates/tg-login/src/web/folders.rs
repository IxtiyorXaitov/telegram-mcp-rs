//! The folders the assistant may read and save files in (`TELEGRAM_ALLOWED_ROOTS`).
//!
//! A browser page cannot open a folder picker that tells the server a path, so folders are
//! typed (or chosen from a few common ones) and checked here: each must be an existing folder.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tg_core::files::parse_allowed_roots_env;

/// The folders, as the server reads them.
pub(crate) const ROOTS: &str = "TELEGRAM_ALLOWED_ROOTS";
/// Lets the folders stand in when an app shares none, or cannot say which.
pub(crate) const FALLBACK: &str = "TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK";

/// The saved folders, as written.
pub(crate) fn saved(vars: &BTreeMap<String, String>) -> Vec<String> {
    parse_allowed_roots_env(vars.get(ROOTS).map(String::as_str))
}

/// A common folder offered on the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Suggestion {
    pub(crate) name: &'static str,
    pub(crate) path: String,
}

fn home(get: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    get("HOME")
        .or_else(|| get("USERPROFILE"))
        .filter(|h| !h.trim().is_empty())
        .map(PathBuf::from)
}

/// Downloads, Desktop and Documents in the home folder, those that exist.
pub(crate) fn suggestions(get: impl Fn(&str) -> Option<String>) -> Vec<Suggestion> {
    let Some(home) = home(&get) else {
        return Vec::new();
    };
    ["Downloads", "Desktop", "Documents"]
        .into_iter()
        .map(|name| (name, home.join(name)))
        .filter(|(_, p)| p.is_dir())
        .map(|(name, p)| Suggestion {
            name,
            path: p.display().to_string(),
        })
        .collect()
}

/// The folder typed as `raw`, checked: `~` stands for the home folder, the path must be
/// complete, and the folder must exist.
pub(crate) fn check(raw: &str, get: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let raw = raw.trim().trim_matches(['"', '\'']).trim();
    if raw.is_empty() {
        return Err("Type the path of a folder.".to_owned());
    }
    let path = match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            let home = home(&get).ok_or("The home folder is not known; type the whole path.")?;
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(raw),
    };
    if !path.is_absolute() {
        return Err(format!(
            "{raw} is not a complete path. Start it from the top, like {}.",
            if cfg!(windows) {
                "C:\\Users\\you\\Documents"
            } else {
                "/Users/you/Documents"
            }
        ));
    }
    let text = trim_separator(&path);
    if parse_allowed_roots_env(Some(&text)) != [text.as_str()] {
        return Err(format!(
            "{text} contains a comma, semicolon or colon, which the settings file uses to \
             separate folders. Rename the folder or choose another one."
        ));
    }
    match std::fs::metadata(&path) {
        Ok(m) if m.is_dir() => Ok(text),
        Ok(_) => Err(format!("{text} is a file, not a folder.")),
        Err(_) => Err(format!("There is no folder {text}.")),
    }
}

/// The path without a trailing separator, except for a root such as `/` or `C:\`.
fn trim_separator(path: &Path) -> String {
    let text = path.display().to_string();
    let trimmed = text.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.ends_with(':') {
        text
    } else {
        trimmed.to_owned()
    }
}

/// The settings that save `folders`: new ones are checked, folders already saved are kept as
/// written. With folders, the server also uses them when an app shares none of its own.
pub(crate) fn changes(
    vars: &BTreeMap<String, String>,
    folders: &[String],
    get: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(&'static str, Option<String>)>, String> {
    let before = saved(vars);
    let mut list: Vec<String> = Vec::new();
    for folder in folders {
        let folder = if before.contains(folder) {
            folder.clone()
        } else {
            check(folder, &get)?
        };
        if !list.contains(&folder) {
            list.push(folder);
        }
    }
    Ok(if list.is_empty() {
        vec![(ROOTS, None)]
    } else {
        vec![
            (ROOTS, Some(list.join(";"))),
            (FALLBACK, Some("1".to_owned())),
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(home: &Path) -> impl Fn(&str) -> Option<String> {
        let home = home.display().to_string();
        move |k| (k == "HOME").then(|| home.clone())
    }

    #[test]
    fn folders_must_exist_and_be_complete_paths() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        std::fs::create_dir_all(home.join("a,b")).unwrap();
        std::fs::write(home.join("file.txt"), "x").unwrap();
        let get = env(home);
        let downloads = home.join("Downloads").display().to_string();
        assert_eq!(check(&downloads, &get).as_deref(), Ok(downloads.as_str()));
        assert_eq!(
            check(&format!(" \"{downloads}/\" "), &get).as_deref(),
            Ok(downloads.as_str())
        );
        assert_eq!(
            check("~/Downloads", &get).as_deref(),
            Ok(downloads.as_str())
        );
        assert!(
            check("Downloads", &get)
                .unwrap_err()
                .contains("not a complete path")
        );
        assert!(check("~other/x", &get).is_err());
        assert!(check("", &get).is_err());
        assert!(
            check("~/missing", &get)
                .unwrap_err()
                .starts_with("There is no folder")
        );
        assert!(check("~/file.txt", &get).unwrap_err().contains("is a file"));
        assert!(check("~/a,b", &get).unwrap_err().contains("comma"));
        if cfg!(unix) {
            assert_eq!(check("/", &get).as_deref(), Ok("/"));
        }
    }

    #[test]
    fn common_folders_are_offered_when_they_exist() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Desktop")).unwrap();
        let found = suggestions(env(dir.path()));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Desktop");
        assert_eq!(suggestions(|_| None), Vec::new());
    }

    #[test]
    fn saving_checks_only_new_folders() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("Documents");
        std::fs::create_dir_all(&docs).unwrap();
        let docs = docs.display().to_string();
        let vars = tg_core::envfile::parse("TELEGRAM_ALLOWED_ROOTS=~/gone;/srv/x\n");
        let get = env(dir.path());
        assert_eq!(
            changes(
                &vars,
                &["~/gone".to_owned(), docs.clone(), docs.clone()],
                &get
            ),
            Ok(vec![
                (ROOTS, Some(format!("~/gone;{docs}"))),
                (FALLBACK, Some("1".to_owned()))
            ])
        );
        assert!(changes(&vars, &["/no/such/folder".to_owned()], &get).is_err());
        assert_eq!(changes(&vars, &[], &get), Ok(vec![(ROOTS, None)]));
        assert_eq!(saved(&vars), ["~/gone", "/srv/x"]);
    }
}
