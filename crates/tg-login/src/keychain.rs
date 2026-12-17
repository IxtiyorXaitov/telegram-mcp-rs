//! The system credential store, reached through the server binary.
//!
//! On macOS a keychain item can be read without a confirmation only by the program that wrote
//! it, and the server reads the secrets at every start. So this program never opens the
//! keychain itself: it runs `telegram-mcp --keychain-helper` next to it for every operation
//! (see `tg_core::secrets`). Without that binary, or on systems without a supported store,
//! every operation fails and the secrets stay in the settings file.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use tg_core::secrets::{self, Op, Outcome, Request, Response, SecretStore};

/// The credential store as seen through the server binary at `exe`.
pub(crate) struct Helper {
    exe: PathBuf,
    service: String,
}

impl Helper {
    pub(crate) fn new(exe: PathBuf) -> Self {
        Self {
            exe,
            service: secrets::service(|k| std::env::var(k).ok()),
        }
    }

    fn run(&self, ops: &[Op]) -> Result<Vec<Outcome>, String> {
        if !cfg!(any(target_os = "macos", windows)) {
            return Err("no system credential store is used on this system".to_owned());
        }
        if !self.exe.is_file() {
            return Err(format!("{} is missing", self.exe.display()));
        }
        let request = serde_json::to_vec(&Request {
            service: self.service.clone(),
            ops: ops.to_vec(),
        })
        .map_err(|e| e.to_string())?;
        let mut child = Command::new(&self.exe)
            .arg(secrets::HELPER_FLAG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{} cannot be started: {e}", self.exe.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&request).map_err(|e| e.to_string())?;
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        let response: Response = serde_json::from_slice(&out.stdout)
            .map_err(|_| "the keychain helper gave no answer".to_owned())?;
        if response.results.len() == ops.len() {
            Ok(response.results)
        } else {
            Err(response
                .results
                .into_iter()
                .find_map(|r| match r {
                    Outcome::Error(e) => Some(e),
                    Outcome::Value(_) => None,
                })
                .unwrap_or_else(|| "the keychain helper gave a short answer".to_owned()))
        }
    }
}

impl SecretStore for Helper {
    fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
        if ops.is_empty() {
            return Vec::new();
        }
        self.run(ops)
            .unwrap_or_else(|e| Outcome::all_failed(ops, &e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_server_binary_fails_every_operation() {
        let helper = Helper::new(PathBuf::from("/nonexistent/telegram-mcp"));
        let ops = [
            Op::Probe,
            Op::Get {
                account: "a".into(),
            },
        ];
        let results = helper.apply(&ops);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| matches!(r, Outcome::Error(_))));
        assert!(!helper.available());
        assert_eq!(helper.apply(&[]), Vec::<Outcome>::new());
    }
}
