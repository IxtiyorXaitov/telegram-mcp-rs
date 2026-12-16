//! Per-user folders: home, cache and state.
//!
//! Every function takes the environment as a lookup so the rules can be tested without
//! touching the process environment. Empty values count as unset.
//!
//! | Folder | macOS | Linux and other Unix | Windows |
//! |---|---|---|---|
//! | home | `HOME`, else `USERPROFILE` | same | same |
//! | cache | `~/Library/Caches/telegram-mcp` | `$XDG_CACHE_HOME/telegram-mcp`, else `~/.cache/telegram-mcp` | `%LOCALAPPDATA%\telegram-mcp` |
//! | state | `$XDG_STATE_HOME/telegram-mcp`, else `~/.local/state/telegram-mcp` | same | `%LOCALAPPDATA%\telegram-mcp` |

use std::path::PathBuf;

/// The folder name used under every base folder.
pub const APP_DIR: &str = "telegram-mcp";

/// The operating system family whose conventions apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    /// macOS.
    MacOs,
    /// Windows.
    Windows,
    /// Linux and every other Unix.
    Unix,
}

impl Os {
    /// The family this program was built for.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

fn var(get: &impl Fn(&str) -> Option<String>, name: &str) -> Option<PathBuf> {
    get(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The home folder: `HOME`, else `USERPROFILE` (set on Windows, where `HOME` usually is not).
#[must_use]
pub fn home_dir(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    var(&get, "HOME").or_else(|| var(&get, "USERPROFILE"))
}

/// `%LOCALAPPDATA%`, else `<home>\AppData\Local`.
fn local_app_data(get: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    var(get, "LOCALAPPDATA").or_else(|| home_dir(get).map(|h| h.join("AppData").join("Local")))
}

/// The base of per-user state files without the app folder: `XDG_STATE_HOME`, else
/// `<home>/.local/state`, else (no home at all, as on some Windows set-ups) `%LOCALAPPDATA%`.
#[must_use]
pub fn state_base(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    var(&get, "XDG_STATE_HOME")
        .or_else(|| home_dir(&get).map(|h| h.join(".local").join("state")))
        .or_else(|| var(&get, "LOCALAPPDATA"))
}

/// The per-user cache folder of this program for `os` (see the module table).
#[must_use]
pub fn cache_dir_for(os: Os, get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let base = match os {
        Os::MacOs => home_dir(&get).map(|h| h.join("Library").join("Caches")),
        Os::Windows => local_app_data(&get),
        Os::Unix => var(&get, "XDG_CACHE_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| home_dir(&get).map(|h| h.join(".cache"))),
    };
    base.map(|b| b.join(APP_DIR))
}

/// [`cache_dir_for`] the current system.
#[must_use]
pub fn cache_dir(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    cache_dir_for(Os::current(), get)
}

/// The per-user state folder of this program for `os` (see the module table).
#[must_use]
pub fn state_dir_for(os: Os, get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let base = match os {
        Os::Windows => local_app_data(&get),
        Os::MacOs | Os::Unix => var(&get, "XDG_STATE_HOME")
            .or_else(|| home_dir(&get).map(|h| h.join(".local").join("state"))),
    };
    base.map(|b| b.join(APP_DIR))
}

/// [`state_dir_for`] the current system.
#[must_use]
pub fn state_dir(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    state_dir_for(Os::current(), get)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    /// A path built with the platform separator.
    fn p(root: &str, parts: &[&str]) -> PathBuf {
        parts
            .iter()
            .fold(PathBuf::from(root), |acc, part| acc.join(part))
    }

    #[test]
    fn home_falls_back_to_userprofile() {
        assert_eq!(home_dir(env(&[("HOME", "/h")])), Some("/h".into()));
        assert_eq!(
            home_dir(env(&[("HOME", ""), ("USERPROFILE", "C:\\Users\\u")])),
            Some("C:\\Users\\u".into())
        );
        assert_eq!(home_dir(env(&[])), None);
    }

    #[test]
    fn cache_folders() {
        let home = env(&[("HOME", "/h")]);
        assert_eq!(
            cache_dir_for(Os::MacOs, &home),
            Some(p("/h", &["Library", "Caches", "telegram-mcp"]))
        );
        assert_eq!(
            cache_dir_for(Os::Unix, &home),
            Some(p("/h", &[".cache", "telegram-mcp"]))
        );
        #[cfg(unix)]
        assert_eq!(
            cache_dir_for(Os::Unix, env(&[("HOME", "/h"), ("XDG_CACHE_HOME", "/c")])),
            Some(p("/c", &["telegram-mcp"]))
        );
        // A relative XDG_CACHE_HOME is invalid and ignored.
        assert_eq!(
            cache_dir_for(Os::Unix, env(&[("HOME", "/h"), ("XDG_CACHE_HOME", "c")])),
            Some(p("/h", &[".cache", "telegram-mcp"]))
        );
        assert_eq!(
            cache_dir_for(Os::Windows, env(&[("LOCALAPPDATA", "/l")])),
            Some(p("/l", &["telegram-mcp"]))
        );
        assert_eq!(
            cache_dir_for(Os::Windows, env(&[("USERPROFILE", "/u")])),
            Some(p("/u", &["AppData", "Local", "telegram-mcp"]))
        );
        assert_eq!(cache_dir_for(Os::Unix, env(&[])), None);
    }

    #[test]
    fn state_folders() {
        assert_eq!(
            state_dir_for(Os::Unix, env(&[("HOME", "/h")])),
            Some(p("/h", &[".local", "state", "telegram-mcp"]))
        );
        assert_eq!(
            state_dir_for(Os::MacOs, env(&[("HOME", "/h"), ("XDG_STATE_HOME", "/s")])),
            Some(p("/s", &["telegram-mcp"]))
        );
        assert_eq!(
            state_dir_for(Os::Windows, env(&[("LOCALAPPDATA", "/l"), ("HOME", "/h")])),
            Some(p("/l", &["telegram-mcp"]))
        );
        assert_eq!(
            state_base(env(&[("USERPROFILE", "/u")])),
            Some(p("/u", &[".local", "state"]))
        );
        assert_eq!(
            state_base(env(&[("LOCALAPPDATA", "/l")])),
            Some(p("/l", &[]))
        );
        assert_eq!(state_base(env(&[])), None);
    }
}
