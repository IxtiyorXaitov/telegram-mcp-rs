//! Error codes and the user-facing error texts of tool failures.
//!
//! A failure is turned into a short, stable reply: a code `<PREFIX>-ERR-<crc32(tool) % 1000>`
//! (the same code for the same tool across restarts), Telegram's constant error name where
//! there is one, and never the exception text, which can embed the request. Persistent logs
//! get one constant line and nothing else.

use std::fmt;

use crate::strconv;

/// Error code prefixes, in the order the automatic prefix search tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    /// `CHAT`.
    Chat,
    /// `MSG`.
    Msg,
    /// `CONTACT`.
    Contact,
    /// `GROUP`.
    Group,
    /// `MEDIA`.
    Media,
    /// `PROFILE`.
    Profile,
    /// `AUTH`.
    Auth,
    /// `ADMIN`.
    Admin,
    /// `FOLDER`.
    Folder,
    /// `PRIVACY`.
    Privacy,
}

impl ErrorCategory {
    /// All categories in declaration order.
    pub const ALL: [Self; 10] = [
        Self::Chat,
        Self::Msg,
        Self::Contact,
        Self::Group,
        Self::Media,
        Self::Profile,
        Self::Auth,
        Self::Admin,
        Self::Folder,
        Self::Privacy,
    ];

    /// The prefix text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "CHAT",
            Self::Msg => "MSG",
            Self::Contact => "CONTACT",
            Self::Group => "GROUP",
            Self::Media => "MEDIA",
            Self::Profile => "PROFILE",
            Self::Auth => "AUTH",
            Self::Admin => "ADMIN",
            Self::Folder => "FOLDER",
            Self::Privacy => "PRIVACY",
        }
    }

    /// The first category whose lowercase name occurs in the function name
    /// (`send_message` has no `msg`, so it gets none).
    #[must_use]
    pub fn for_function(function_name: &str) -> Option<Self> {
        let lowered = strconv::lower(function_name);
        Self::ALL
            .into_iter()
            .find(|c| lowered.contains(&c.as_str().to_ascii_lowercase()))
    }
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the code of an error reply is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodePrefix {
    /// Derived from the function name, `GEN` when nothing matches.
    #[default]
    Auto,
    /// A fixed category.
    Category(ErrorCategory),
    /// The fixed code `VALIDATION-001`.
    Validation,
}

/// The code used for validation failures.
pub const VALIDATION_CODE: &str = "VALIDATION-001";

/// `zlib.crc32(name.encode()) % 1000`.
#[must_use]
pub fn tool_crc(function_name: &str) -> u32 {
    crc32fast::hash(function_name.as_bytes()) % 1000
}

/// The error code for a failure in `function_name`.
#[must_use]
pub fn error_code(function_name: &str, prefix: CodePrefix) -> String {
    let prefix = match prefix {
        CodePrefix::Validation => return VALIDATION_CODE.to_owned(),
        CodePrefix::Category(c) => c.as_str(),
        CodePrefix::Auto => {
            ErrorCategory::for_function(function_name).map_or("GEN", |c| c.as_str())
        }
    };
    format!("{prefix}-ERR-{:03}", tool_crc(function_name))
}

/// What went wrong, as far as the reply text is concerned.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// The reference needs the user's help (`AliasNeedsUser`); the payload is returned as is.
    AliasNeedsUser(String),
    /// The local flood gate or breaker deferred the call.
    RateLimited {
        /// Seconds to wait.
        retry_after_sec: f64,
    },
    /// An access policy refused the chat. `public_message` is shown when no user message is
    /// given.
    AccessDenied {
        /// Message safe to show.
        public_message: Option<String>,
    },
    /// Input validation failed.
    Validation,
    /// Telegram answered `FLOOD_WAIT` (or another flood wait); `seconds` is the reported wait.
    FloodWait {
        /// Reported wait, if known.
        seconds: Option<u64>,
    },
    /// The client met a TL constructor it does not know (schema drift).
    SchemaDrift,
    /// Any other RPC error.
    Rpc {
        /// RPC error code.
        code: i32,
        /// RPC error message as Telegram sent it.
        message: String,
    },
    /// Anything else.
    Other,
}

/// The reply for a failure, plus what the flood gate should learn from it.
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorReply {
    /// The text returned to the client.
    pub text: String,
    /// For a flood wait: the seconds to report to the flood gate and breaker (0 when unknown).
    pub flood_wait_seconds: Option<f64>,
}

/// Start of the reply to a real Telegram flood wait.
pub const FLOOD_WAIT_REPLY_PREFIX: &str = "Rate limit exceeded (FloodWait)";

/// The generic access-denied text used when a refusal carries no message.
pub const ACCESS_DENIED_DEFAULT: &str =
    "Access to chat is restricted by privacy policy (TELEGRAM_BLOCKED_CHAT_IDS).";

/// Sees the text of every error reply built by [`format_error`].
static OBSERVER: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

/// Registers the function that sees every error reply, so a caller can tell an error reply
/// from a normal result (the server marks such results as errors). Only the first call has an
/// effect.
pub fn observe_errors(observer: fn(&str)) {
    let _ = OBSERVER.set(observer);
}

/// The reply text for a failed tool call, with its stable error code.
///
/// `rate_limited_message` builds the flood-gate reply (it lives with the flood gate); it is
/// only called for [`Failure::RateLimited`]. Logs one constant line at ERROR for real failures;
/// nothing about the error itself is logged. Every reply except a request for the user to
/// pick an alias is passed to the [`observe_errors`] observer.
pub fn format_error(
    function_name: &str,
    failure: &Failure,
    prefix: CodePrefix,
    user_message: Option<&str>,
    rate_limited_message: impl FnOnce(&str, f64) -> String,
) -> ErrorReply {
    let reply = build_error(
        function_name,
        failure,
        prefix,
        user_message,
        rate_limited_message,
    );
    if !matches!(failure, Failure::AliasNeedsUser(_))
        && let Some(observer) = OBSERVER.get()
    {
        observer(&reply.text);
    }
    reply
}

fn build_error(
    function_name: &str,
    failure: &Failure,
    prefix: CodePrefix,
    user_message: Option<&str>,
    rate_limited_message: impl FnOnce(&str, f64) -> String,
) -> ErrorReply {
    let reply = |text: String| ErrorReply {
        text,
        flood_wait_seconds: None,
    };
    let mut user_message = user_message.filter(|m| !m.is_empty()).map(str::to_owned);
    match failure {
        Failure::AliasNeedsUser(payload) => return reply(payload.clone()),
        Failure::RateLimited { retry_after_sec } => {
            tracing::warn!("Floodgate defers internal operation; returning a rate-limit reply.");
            return reply(rate_limited_message(function_name, *retry_after_sec));
        }
        Failure::AccessDenied { public_message } if user_message.is_none() => {
            user_message = Some(
                public_message
                    .clone()
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| ACCESS_DENIED_DEFAULT.to_owned()),
            );
        }
        _ => {}
    }
    let code = error_code(function_name, prefix);

    if let Failure::FloodWait { seconds } = failure {
        let seconds = seconds.unwrap_or(0);
        tracing::warn!("Telegram FloodWait; retry only after the reported delay.");
        #[allow(clippy::cast_precision_loss)]
        let flood_wait_seconds = Some(seconds as f64);
        let text = user_message.unwrap_or_else(|| {
            let wait = if seconds > 0 {
                format!("{seconds} seconds")
            } else {
                "an unknown duration".to_owned()
            };
            format!(
                "{FLOOD_WAIT_REPLY_PREFIX}: Telegram requires waiting {wait} before repeating \
                 this operation. Do NOT retry immediately (code: {code})."
            )
        });
        return ErrorReply {
            text,
            flood_wait_seconds,
        };
    }

    tracing::error!("Telegram MCP operation failed; see the returned stable error code.");

    if let Some(message) = user_message {
        return reply(message);
    }
    let text = match failure {
        Failure::SchemaDrift => format!(
            "MTProto schema mismatch: this build does not know an object the server sent. \
             This is NOT a missing user or chat — the data arrived, parsing it failed. \
             Update the server; if it is already the latest release, its schema is behind the \
             current layer (code: {code})."
        ),
        Failure::Rpc {
            code: rpc_code,
            message,
        } => {
            format!(
                "An error occurred (code: {code}): Telegram returned {}.",
                rpc_error_report(*rpc_code, message)
            )
        }
        _ => format!("An error occurred (code: {code})."),
    };
    reply(text)
}

/// `NAME (ClassName)` for an RPC error, or just `ClassName` when there is no constant name
/// to show for it.
///
/// The class comes from the error table. Errors listed there without a number capture
/// map back to their table name; base-class errors (`BadRequestError` and friends, and plain
/// `RPCError` for unknown codes) report the raw message; numbered errors such as
/// `FloodWaitError` report the class alone. A name is only shown if it matches `[A-Z0-9_]+`.
#[must_use]
pub fn rpc_error_report(code: i32, message: &str) -> String {
    let classified = tl_api::errors::classify(code, message);
    let name: Option<&str> = match classified.spec {
        Some(spec) if spec.capture.is_none() => {
            // `{class: name}` built from `{name: class}`: the last listed name wins.
            tl_api::errors::ERRORS
                .iter()
                .rev()
                .find(|e| e.capture.is_none() && e.class_name == spec.class_name)
                .map(|e| e.name)
        }
        Some(_) => None,
        None => Some(message),
    };
    match name.filter(|n| is_error_constant(n)) {
        Some(name) => format!("{name} ({})", classified.class_name),
        None => classified.class_name.to_owned(),
    }
}

fn is_error_constant(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether the error message mentions `PREMIUM` (case-insensitive).
#[must_use]
pub fn is_premium_rpc_error(message: &str) -> bool {
    strconv::upper(message).contains("PREMIUM")
}

/// The RPC errors that mean a peer reference is dead or malformed (so a saved alias for it is
/// stale): `CHAT_ID_INVALID`, `PEER_ID_INVALID`, `USER_ID_INVALID`, `CHANNEL_INVALID`,
/// `CHANNEL_PRIVATE`.
#[must_use]
pub fn is_peer_error(code: i32, message: &str) -> bool {
    let classified = tl_api::errors::classify(code, message);
    matches!(
        classified.class_name,
        "ChatIdInvalidError"
            | "PeerIdInvalidError"
            | "UserIdInvalidError"
            | "ChannelInvalidError"
            | "ChannelPrivateError"
    )
}

/// The reply for a privacy refusal: the reason itself (logged under the
/// privacy category), or the generic access-denied text when there is none.
#[must_use]
pub fn privacy_refusal(tool_name: &str, reason: Option<&str>) -> String {
    format_error(
        tool_name,
        &Failure::AccessDenied {
            public_message: None,
        },
        CodePrefix::Category(ErrorCategory::Privacy),
        reason,
        |_, _| String::new(),
    )
    .text
}

/// A validation failure reply (`VALIDATION-001`): the message itself.
#[must_use]
pub fn validation_refusal(tool_name: &str, message: &str) -> String {
    format_error(
        tool_name,
        &Failure::Validation,
        CodePrefix::Validation,
        Some(message),
        |_, _| String::new(),
    )
    .text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(name: &str, failure: &Failure) -> String {
        format_error(name, failure, CodePrefix::Auto, None, |t, s| {
            format!("gate {t} {s}")
        })
        .text
    }

    #[test]
    fn prefixes() {
        assert_eq!(
            ErrorCategory::for_function("get_contact_chats"),
            Some(ErrorCategory::Chat)
        );
        assert_eq!(ErrorCategory::for_function("send_message"), None);
        assert_eq!(
            ErrorCategory::for_function("edit_admin_rights"),
            Some(ErrorCategory::Admin)
        );
        assert_eq!(
            ErrorCategory::for_function("GET_MSG"),
            Some(ErrorCategory::Msg)
        );
        assert_eq!(error_code("x", CodePrefix::Validation), "VALIDATION-001");
        assert_eq!(
            error_code("send_message", CodePrefix::Auto),
            format!("GEN-ERR-{:03}", crc32fast::hash(b"send_message") % 1000)
        );
        assert_eq!(
            error_code("t", CodePrefix::Category(ErrorCategory::Privacy)),
            format!("PRIVACY-ERR-{:03}", crc32fast::hash(b"t") % 1000)
        );
        assert_eq!(ErrorCategory::Folder.to_string(), "FOLDER");
    }

    #[test]
    fn replies() {
        assert_eq!(fmt("x", &Failure::AliasNeedsUser("{}".into())), "{}");
        assert_eq!(
            fmt(
                "x",
                &Failure::RateLimited {
                    retry_after_sec: 2.0
                }
            ),
            "gate x 2"
        );
        assert_eq!(
            fmt(
                "x",
                &Failure::AccessDenied {
                    public_message: None
                }
            ),
            ACCESS_DENIED_DEFAULT
        );
        assert_eq!(
            fmt(
                "x",
                &Failure::AccessDenied {
                    public_message: Some("nope".into())
                }
            ),
            "nope"
        );
        let code = error_code("get_chat", CodePrefix::Auto);
        assert_eq!(
            fmt("get_chat", &Failure::Other),
            format!("An error occurred (code: {code}).")
        );
        assert!(fmt("get_chat", &Failure::SchemaDrift).starts_with("MTProto schema mismatch"));
        assert_eq!(
            fmt(
                "get_chat",
                &Failure::Rpc {
                    code: 400,
                    message: "CHAT_ADMIN_REQUIRED".into()
                }
            ),
            format!(
                "An error occurred (code: {code}): Telegram returned CHAT_ADMIN_REQUIRED \
                 (ChatAdminRequiredError)."
            )
        );
        let flood = format_error(
            "send_message",
            &Failure::FloodWait { seconds: Some(42) },
            CodePrefix::Auto,
            None,
            |_, _| String::new(),
        );
        assert_eq!(flood.flood_wait_seconds, Some(42.0));
        assert!(flood.text.starts_with(
            "Rate limit exceeded (FloodWait): Telegram requires waiting 42 seconds before \
             repeating this operation. Do NOT retry immediately (code: GEN-ERR-"
        ));
        let unknown = fmt("x", &Failure::FloodWait { seconds: None });
        assert!(unknown.contains("waiting an unknown duration before"));
        let custom = format_error(
            "x",
            &Failure::FloodWait { seconds: Some(5) },
            CodePrefix::Auto,
            Some("custom"),
            |_, _| String::new(),
        );
        assert_eq!(custom.text, "custom");
        assert_eq!(custom.flood_wait_seconds, Some(5.0));
        assert_eq!(
            validation_refusal("x", "Invalid chat_id: 1."),
            "Invalid chat_id: 1."
        );
        assert_eq!(privacy_refusal("x", Some("why")), "why");
        assert_eq!(privacy_refusal("x", None), ACCESS_DENIED_DEFAULT);
        assert_eq!(privacy_refusal("x", Some("")), ACCESS_DENIED_DEFAULT);
    }

    #[test]
    fn rpc_names() {
        assert_eq!(
            rpc_error_report(400, "PEER_ID_INVALID"),
            "PEER_ID_INVALID (PeerIdInvalidError)"
        );
        assert_eq!(rpc_error_report(420, "FLOOD_WAIT_5"), "FloodWaitError");
        assert_eq!(
            rpc_error_report(400, "SOME_NEW_ERROR"),
            "SOME_NEW_ERROR (BadRequestError)"
        );
        assert_eq!(
            rpc_error_report(418, "SOME_NEW_ERROR"),
            "SOME_NEW_ERROR (RPCError)"
        );
        assert_eq!(rpc_error_report(400, "Chat not found"), "BadRequestError");
        assert!(is_premium_rpc_error("premium_account_required"));
        assert!(!is_premium_rpc_error("PEER_FLOOD"));
        assert!(is_peer_error(400, "CHANNEL_PRIVATE"));
        assert!(!is_peer_error(400, "PEER_FLOOD"));
    }
}
