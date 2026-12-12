//! Account labels and account selection messages.
//!
//! A label appears in env var names (`TELEGRAM_SESSION_STRING_<LABEL>`), as the `account`
//! argument of tools, and as the key of every per-account table (flood gate, breaker, locks).
//! Every consumer derives the same canonical spelling, so `MY-WORK`, ` my_work ` and `my-work`
//! all name one account.

use crate::strconv;

/// The canonical label: whitespace trimmed, lowercased, `-` replaced by `_`.
#[must_use]
pub fn canonical_account_label(label: &str) -> String {
    strconv::lower(strconv::strip(label)).replace('-', "_")
}

/// The env var suffix for a label (uppercased), as in `TELEGRAM_SESSION_STRING_<SUFFIX>`.
#[must_use]
pub fn env_suffix(label: &str) -> String {
    strconv::upper(label)
}

/// Error from [`AccountSet::select`]. The display texts are shown to the client as is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountError {
    /// No account given while several are configured.
    #[error("Account is required. Available accounts: {available}")]
    Required {
        /// Labels joined with `", "`, in configuration order.
        available: String,
    },
    /// The given label is not configured. `raw` is the spelling the caller used.
    #[error("Unknown account '{raw}'. Available accounts: {available}")]
    Unknown {
        /// The account argument as given.
        raw: String,
        /// Labels joined with `", "`, in configuration order.
        available: String,
    },
}

/// The configured account labels, in discovery order (which is the order of fan-out output).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountSet {
    labels: Vec<String>,
}

impl AccountSet {
    /// Builds the set from canonical labels. A label given twice keeps its first position.
    #[must_use]
    pub fn new<I, S>(labels: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut out: Vec<String> = Vec::new();
        for label in labels {
            let label = label.into();
            if !out.contains(&label) {
                out.push(label);
            }
        }
        Self { labels: out }
    }

    /// Labels in order.
    #[must_use]
    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    /// Number of accounts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.labels.len()
    }

    /// True when no account is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    /// Whether more than one account is configured.
    #[must_use]
    pub fn is_multi(&self) -> bool {
        self.labels.len() > 1
    }

    /// The sole label in single-account mode.
    #[must_use]
    pub fn sole(&self) -> Option<&str> {
        match self.labels.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    /// The labels joined with `", "`.
    #[must_use]
    pub fn joined(&self) -> String {
        self.labels.join(", ")
    }

    /// Picks the label a tool call runs under.
    ///
    /// # Errors
    /// [`AccountError::Required`] when `account` is `None` and there is not exactly one
    /// account, [`AccountError::Unknown`] when the canonical label is not configured.
    pub fn select(&self, account: Option<&str>) -> Result<&str, AccountError> {
        match account {
            None => self.sole().ok_or_else(|| AccountError::Required {
                available: self.joined(),
            }),
            Some(raw) => {
                let label = canonical_account_label(raw);
                self.labels
                    .iter()
                    .find(|l| **l == label)
                    .map(String::as_str)
                    .ok_or_else(|| AccountError::Unknown {
                        raw: raw.to_owned(),
                        available: self.joined(),
                    })
            }
        }
    }

    /// The label the flood gate charges for a call: the canonical `account` when given, else
    /// the sole label in single mode, else `None` (multi-mode without an account).
    #[must_use]
    pub fn gate_label(&self, account: Option<&str>) -> Option<String> {
        match account {
            Some(raw) => Some(canonical_account_label(raw)),
            None if !self.is_multi() => self.labels.first().cloned(),
            None => None,
        }
    }

    /// The reply of a write tool called without `account` in multi-account mode.
    #[must_use]
    pub fn account_required_message(&self) -> String {
        format!(
            "Error: 'account' is required. Available accounts: {}",
            self.joined()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical() {
        assert_eq!(canonical_account_label(" My-Work "), "my_work");
        assert_eq!(canonical_account_label("\u{a0}ΑΣ-x"), "ας_x");
        assert_eq!(env_suffix("my_work"), "MY_WORK");
    }

    #[test]
    fn selection() {
        let one = AccountSet::new(["default"]);
        assert_eq!(one.select(None), Ok("default"));
        assert_eq!(one.gate_label(None).as_deref(), Some("default"));
        let many = AccountSet::new(["work", "home", "work"]);
        assert_eq!(many.len(), 2);
        assert!(many.is_multi());
        assert_eq!(
            many.select(None).unwrap_err().to_string(),
            "Account is required. Available accounts: work, home"
        );
        assert_eq!(many.select(Some("HOME")), Ok("home"));
        assert_eq!(
            many.select(Some("Nope-1")).unwrap_err().to_string(),
            "Unknown account 'Nope-1'. Available accounts: work, home"
        );
        assert_eq!(many.gate_label(None), None);
        assert_eq!(many.gate_label(Some("W-1")).as_deref(), Some("w_1"));
        assert_eq!(
            many.account_required_message(),
            "Error: 'account' is required. Available accounts: work, home"
        );
        assert!(AccountSet::default().is_empty());
        assert_eq!(
            AccountSet::default().select(None).unwrap_err().to_string(),
            "Account is required. Available accounts: "
        );
    }
}
