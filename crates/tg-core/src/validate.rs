//! The first step of ID validation: reading one chat or user ID argument.
//!
//! An argument is an integer, a numeric string, a saved alias, a username/phone-like handle,
//! or free text. Free text in a chat parameter may still name a dialog by its exact title; that
//! lookup needs the client, so [`check_id`] returns [`IdCheck::NeedsTitleLookup`] and the caller
//! finishes with [`after_title_lookup`]. The policy checks that follow live in
//! [`crate::policy`].

use crate::aliases::{AliasRef, Aliases, AskKind, alias_ask_payload, apply_alias, is_handle_like};
use crate::policy::is_chat_param;
use crate::strconv::{self, WideInt};

/// An ID argument as the tool received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdValue<'a> {
    /// A JSON integer, of any size.
    Int(WideInt),
    /// A JSON string.
    Str(&'a str),
    /// Anything else, already rendered as text (`1.5`, `True`, `[1]`).
    Other(&'a str),
}

/// The outcome of [`check_id`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdCheck {
    /// An integer ID.
    Id(i64),
    /// An ID resolved from a saved alias; the wording is kept.
    Alias(AliasRef),
    /// A username, phone or other handle, resolved later by the client.
    Handle(String),
    /// Free text in a chat parameter that no alias covers: look for a dialog with exactly
    /// this title, then call [`after_title_lookup`].
    NeedsTitleLookup(String),
    /// The validation failed with this message (a plain sentence or an ask-the-user JSON
    /// payload). It is the `user_message` of a `VALIDATION-001` error.
    Invalid(String),
}

fn out_of_range(param: &str, shown: &str) -> IdCheck {
    IdCheck::Invalid(format!(
        "Invalid {param}: {shown}. ID is out of the valid integer range."
    ))
}

/// Reads one ID argument named `param`, up to the dialog-title lookup.
#[must_use]
pub fn check_id(value: &IdValue<'_>, param: &str, aliases: &Aliases, fuzzy: bool) -> IdCheck {
    match value {
        IdValue::Int(int) => match int.as_i64() {
            Some(id) => IdCheck::Id(id),
            None => out_of_range(param, &int.to_string()),
        },
        IdValue::Str(text) => {
            // Integer parsing also fails on more than 4300 digits; such text is then read as a
            // name, like any other non-numeric string.
            if let Some(int) = strconv::parse_int(text) {
                return match int.as_i64() {
                    Some(id) => IdCheck::Id(id),
                    None => out_of_range(param, text),
                };
            }
            if let Some(id) = apply_alias(text, aliases) {
                return IdCheck::Alias(AliasRef {
                    id,
                    wording: (*text).to_owned(),
                });
            }
            if is_handle_like(text) {
                return IdCheck::Handle((*text).to_owned());
            }
            if is_chat_param(param) {
                return IdCheck::NeedsTitleLookup((*text).to_owned());
            }
            IdCheck::Invalid(alias_ask_payload(
                text,
                AskKind::Unknown,
                None,
                aliases,
                fuzzy,
            ))
        }
        IdValue::Other(shown) => IdCheck::Invalid(format!(
            "Invalid {param}: {shown}. Type must be an integer or a string."
        )),
    }
}

/// Finishes a [`IdCheck::NeedsTitleLookup`]: the dialog found by title, or the ask-the-user
/// payload when there was none (or more than one).
#[must_use]
pub fn after_title_lookup(
    reference: &str,
    found: Option<i64>,
    aliases: &Aliases,
    fuzzy: bool,
) -> IdCheck {
    match found {
        Some(id) => IdCheck::Alias(AliasRef {
            id,
            wording: reference.to_owned(),
        }),
        None => IdCheck::Invalid(alias_ask_payload(
            reference,
            AskKind::Unknown,
            None,
            aliases,
            fuzzy,
        )),
    }
}

/// The comparison key of `match_dialog_title`: whitespace runs collapsed, then casefolded.
/// A dialog matches when its key equals the reference's key; only a single match counts.
#[must_use]
pub fn dialog_title_key(title: &str) -> String {
    strconv::casefold(&strconv::collapse_whitespace(title))
}

/// A boolean env value: `1`, `true`, `yes`, `on` (any case, trimmed) are true, anything else
/// is false; `default` when unset.
#[must_use]
pub fn parse_bool_env(value: Option<&str>, default: bool) -> bool {
    value.map_or(default, |v| {
        matches!(
            strconv::lower(strconv::strip(v)).as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aliases::AliasRecord;

    fn aliases() -> Aliases {
        let mut a = Aliases::new();
        a.insert("андрей бекендер".into(), AliasRecord::from_id(42));
        a
    }

    #[test]
    fn integers_and_numeric_strings() {
        let a = aliases();
        assert_eq!(
            check_id(&IdValue::Int(WideInt::Small(-5)), "chat_id", &a, true),
            IdCheck::Id(-5)
        );
        assert_eq!(
            check_id(&IdValue::Str(" -100 "), "chat_id", &a, true),
            IdCheck::Id(-100)
        );
        assert_eq!(
            check_id(&IdValue::Str("1_000"), "chat_id", &a, true),
            IdCheck::Id(1000)
        );
        let big = strconv::parse_int("9223372036854775808").unwrap();
        assert_eq!(
            check_id(&IdValue::Int(big), "chat_id", &a, true),
            IdCheck::Invalid(
                "Invalid chat_id: 9223372036854775808. ID is out of the valid integer range."
                    .into()
            )
        );
        assert_eq!(
            check_id(&IdValue::Str(" 9223372036854775808"), "user_id", &a, true),
            IdCheck::Invalid(
                "Invalid user_id:  9223372036854775808. ID is out of the valid integer range."
                    .into()
            )
        );
        assert_eq!(
            check_id(&IdValue::Other("1.5"), "chat_id", &a, true),
            IdCheck::Invalid("Invalid chat_id: 1.5. Type must be an integer or a string.".into())
        );
    }

    #[test]
    fn text_references() {
        let a = aliases();
        assert_eq!(
            check_id(&IdValue::Str("Андрей Бекендер"), "chat_id", &a, true),
            IdCheck::Alias(AliasRef {
                id: 42,
                wording: "Андрей Бекендер".into()
            })
        );
        assert_eq!(
            check_id(&IdValue::Str("@durov"), "chat_id", &a, true),
            IdCheck::Handle("@durov".into())
        );
        assert_eq!(
            check_id(&IdValue::Str("Team chat"), "chat_id", &a, true),
            IdCheck::NeedsTitleLookup("Team chat".into())
        );
        let IdCheck::Invalid(payload) = check_id(&IdValue::Str("Team chat"), "user_id", &a, true)
        else {
            panic!("expected an ask payload");
        };
        assert!(payload.starts_with("{\"error\": \"unknown_contact\""));
        assert_eq!(
            after_title_lookup("Team chat", Some(-7), &a, true),
            IdCheck::Alias(AliasRef {
                id: -7,
                wording: "Team chat".into()
            })
        );
        assert!(matches!(
            after_title_lookup("Team chat", None, &a, true),
            IdCheck::Invalid(_)
        ));
        let long = "1".repeat(4301);
        assert!(matches!(
            check_id(&IdValue::Str(&long), "user_id", &a, true),
            IdCheck::Handle(_) | IdCheck::Invalid(_)
        ));
    }

    #[test]
    fn helpers() {
        assert_eq!(dialog_title_key("  Team\u{a0}  CHAT "), "team chat");
        assert_eq!(dialog_title_key("Straße"), "strasse");
        assert!(parse_bool_env(None, true));
        assert!(!parse_bool_env(None, false));
        assert!(parse_bool_env(Some(" YES "), false));
        assert!(!parse_bool_env(Some(""), true));
    }
}
