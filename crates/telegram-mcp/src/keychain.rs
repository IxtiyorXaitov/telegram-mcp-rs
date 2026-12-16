//! The system credential store and the `--keychain-helper` mode.
//!
//! macOS asks for confirmation when a program reads a keychain item that another program
//! wrote. The server reads the secrets at every start, so it is also the only program that
//! writes them: `telegram-mcp-login` runs `telegram-mcp --keychain-helper`, sends a
//! [`Request`] on stdin and reads the [`Response`] from stdout. This mode is not the MCP
//! server; stdout carries only that one reply.
//!
//! macOS uses the login keychain and Windows the Credential Manager. Other systems have no
//! store here and every operation fails, so the setup page keeps the values in the settings file.

use std::io::{Read as _, Write as _};
use std::process::ExitCode;

use tg_core::secrets::{self, Outcome, Request, Response, SecretStore};

/// Largest request read from stdin.
const MAX_REQUEST: u64 = 1 << 20;

/// The credential store of this system for `service`.
pub(crate) fn store(service: &str) -> Box<dyn SecretStore> {
    #[cfg(any(target_os = "macos", windows))]
    {
        Box::new(native::Native::new(service))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = service;
        Box::new(secrets::NoStore)
    }
}

/// The reply to one request.
fn answer(input: &[u8], store_for: impl Fn(&str) -> Box<dyn SecretStore>) -> Response {
    let request: Request = match serde_json::from_slice(input) {
        Ok(r) => r,
        Err(e) => {
            return Response {
                results: vec![Outcome::Error(format!("unreadable request: {e}"))],
            };
        }
    };
    if !secrets::allowed_service(&request.service) {
        return Response {
            results: Outcome::all_failed(&request.ops, "unknown service"),
        };
    }
    let results = store_for(&request.service).apply(&request.ops);
    Response { results }
}

/// Runs the helper: one request from stdin, one reply on stdout.
pub(crate) fn helper() -> ExitCode {
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().take(MAX_REQUEST).read_to_end(&mut input) {
        crate::report(&format!("Error: cannot read the request: {e}"));
        return ExitCode::FAILURE;
    }
    let response = answer(&input, store);
    let Ok(bytes) = serde_json::to_vec(&response) else {
        return ExitCode::FAILURE;
    };
    let mut out = std::io::stdout().lock();
    match out.write_all(&bytes).and_then(|()| out.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(any(target_os = "macos", windows))]
mod native {
    use std::sync::Arc;

    use keyring_core::{CredentialStore, Entry, Error};
    use tg_core::secrets::{Op, Outcome, SecretStore};

    /// An account no item is ever created for; reading it checks that the store answers.
    const PROBE: &str = "probe (never stored)";

    pub(super) struct Native {
        service: String,
        store: Result<Arc<CredentialStore>, String>,
    }

    impl Native {
        pub(super) fn new(service: &str) -> Self {
            #[cfg(target_os = "macos")]
            let store = apple_native_keyring_store::keychain::Store::new()
                .map(|s| -> Arc<CredentialStore> { s });
            #[cfg(windows)]
            let store =
                windows_native_keyring_store::Store::new().map(|s| -> Arc<CredentialStore> { s });
            Self {
                service: service.to_owned(),
                store: store.map_err(|e| e.to_string()),
            }
        }

        fn entry(&self, account: &str) -> Result<Entry, String> {
            let store = self.store.as_ref().map_err(Clone::clone)?;
            Entry::new_in_store(store, &self.service, account).map_err(|e| e.to_string())
        }

        fn run(&self, op: &Op) -> Result<Option<String>, String> {
            match op {
                Op::Probe => match self.entry(PROBE)?.get_password() {
                    Ok(_) | Err(Error::NoEntry) => Ok(None),
                    Err(e) => Err(e.to_string()),
                },
                Op::Get { account } => match self.entry(account)?.get_password() {
                    Ok(v) => Ok(Some(v)),
                    Err(Error::NoEntry) => Ok(None),
                    Err(e) => Err(e.to_string()),
                },
                Op::Set { account, value } => self
                    .entry(account)?
                    .set_password(value)
                    .map(|()| None)
                    .map_err(|e| e.to_string()),
                Op::Delete { account } => match self.entry(account)?.delete_credential() {
                    Ok(()) | Err(Error::NoEntry) => Ok(None),
                    Err(e) => Err(e.to_string()),
                },
            }
        }
    }

    impl SecretStore for Native {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            ops.iter()
                .map(|op| match self.run(op) {
                    Ok(v) => Outcome::Value(v),
                    Err(e) => Outcome::Error(e),
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use tg_core::secrets::Op;

    use super::*;

    struct Echo;

    impl SecretStore for Echo {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            ops.iter()
                .map(|op| match op {
                    Op::Get { account } => Outcome::Value(Some(account.clone())),
                    _ => Outcome::Value(None),
                })
                .collect()
        }
    }

    fn reply(input: &str) -> String {
        serde_json::to_string(&answer(input.as_bytes(), |_| Box::new(Echo))).unwrap()
    }

    #[test]
    fn requests_are_answered_in_order() {
        assert_eq!(
            reply(
                r#"{"service":"telegram-mcp","ops":[{"op":"probe"},{"op":"get","account":"a"}]}"#
            ),
            r#"{"results":[{"value":null},{"value":"a"}]}"#
        );
    }

    #[test]
    fn foreign_services_and_bad_input_are_refused() {
        assert_eq!(
            reply(r#"{"service":"other","ops":[{"op":"get","account":"a"}]}"#),
            r#"{"results":[{"error":"unknown service"}]}"#
        );
        assert!(reply("not json").starts_with(r#"{"results":[{"error":"unreadable request"#));
    }
}
