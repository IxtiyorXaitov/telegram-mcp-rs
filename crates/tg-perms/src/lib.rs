//! Private files: readable and writable by the current user only.
//!
//! On Unix the callers create such files with mode 0600, which is enough. Windows gives a new
//! file the access list of its folder, which other accounts can often read, so there the list
//! is replaced by a single entry for the current user. That is done with the system's `icacls`
//! tool, so no unsafe system calls are needed.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Restricts `path` to the current user. Does nothing outside Windows, where the callers set
/// the file mode themselves.
///
/// # Errors
/// On Windows: the current user is unknown, or `icacls` cannot be started or fails.
pub fn restrict(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        run(path, |k| std::env::var(k).ok())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

/// Like [`restrict`], but a failure is only logged: the file stays usable, just less private.
pub fn restrict_or_warn(path: &Path) {
    if let Err(e) = restrict(path) {
        tracing::warn!(
            "{} could not be limited to the current user: {e}",
            path.display()
        );
    }
}

/// The account to grant access to, from the environment read by `get`: `DOMAIN\user`, or the
/// bare user name when no domain is set.
#[must_use]
pub fn current_user(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set = |k: &str| {
        get(k)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let user = set("USERNAME")?;
    Some(match set("USERDOMAIN") {
        Some(domain) => format!("{domain}\\{user}"),
        None => user,
    })
}

/// The `icacls` program and the arguments that leave `path` to `user` alone: inherited entries
/// are removed and `user` gets full control in place of any grant it had. The program is taken
/// from the Windows folder (`SystemRoot`, read by `get`) rather than looked up on `PATH`.
#[must_use]
pub fn icacls_command(
    path: &Path,
    user: &str,
    get: impl Fn(&str) -> Option<String>,
) -> (PathBuf, Vec<OsString>) {
    let program = get("SystemRoot")
        .filter(|v| !v.trim().is_empty())
        .map_or_else(
            || PathBuf::from("icacls.exe"),
            |root| PathBuf::from(root).join("System32").join("icacls.exe"),
        );
    let args = vec![
        path.as_os_str().to_owned(),
        OsString::from("/inheritance:r"),
        OsString::from("/grant:r"),
        OsString::from(format!("{user}:(F)")),
        OsString::from("/q"),
    ];
    (program, args)
}

#[cfg(windows)]
fn run(path: &Path, get: impl Fn(&str) -> Option<String>) -> io::Result<()> {
    use std::process::{Command, Stdio};

    let user = current_user(&get)
        .ok_or_else(|| io::Error::other("USERNAME is not set, so the current user is unknown"))?;
    let (program, args) = icacls_command(path, &user, &get);
    // Nothing may reach this process's stdout: the server uses it as its MCP channel.
    let out = Command::new(&program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "icacls failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn the_user_carries_its_domain() {
        assert_eq!(
            current_user(env(&[("USERNAME", "alice"), ("USERDOMAIN", "PC-1")])).as_deref(),
            Some("PC-1\\alice")
        );
        assert_eq!(
            current_user(env(&[("USERNAME", "alice"), ("USERDOMAIN", " ")])).as_deref(),
            Some("alice")
        );
        assert_eq!(current_user(env(&[("USERDOMAIN", "PC-1")])), None);
        assert_eq!(current_user(env(&[("USERNAME", "")])), None);
    }

    #[test]
    fn icacls_drops_inherited_entries_and_grants_the_user_alone() {
        let path = Path::new("C:\\Users\\Alice Smith\\AppData\\Roaming\\telegram-mcp\\.env");
        let (program, args) = icacls_command(
            path,
            "PC-1\\Alice Smith",
            env(&[("SystemRoot", "C:\\Windows")]),
        );
        assert_eq!(
            program,
            PathBuf::from("C:\\Windows")
                .join("System32")
                .join("icacls.exe")
        );
        assert_eq!(
            args,
            [
                path.as_os_str(),
                "/inheritance:r".as_ref(),
                "/grant:r".as_ref(),
                "PC-1\\Alice Smith:(F)".as_ref(),
                "/q".as_ref(),
            ]
        );
        let (program, _) = icacls_command(path, "a", env(&[]));
        assert_eq!(program, PathBuf::from("icacls.exe"));
    }

    #[test]
    fn restricting_never_fails_outside_windows() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        if cfg!(windows) {
            return;
        }
        assert!(restrict(&file).is_ok());
        restrict_or_warn(&file);
    }
}
