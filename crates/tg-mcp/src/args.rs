//! Validated tool arguments and typed accessors.
//!
//! By the time a handler sees [`Args`], the raw JSON has been validated and
//! coerced against the tool's schema (see [`crate::validate`]): every declared
//! parameter is present, optional ones carry their defaults, and each value
//! already has its declared JSON type. Handlers can therefore either pull
//! single values:
//!
//! ```
//! # use tg_mcp::{Args, ChatRef, ToolError};
//! # fn demo(args: &Args) -> Result<(), ToolError> {
//! let chat: ChatRef = args.get("chat_id")?;
//! let limit: i64 = args.get("limit")?;
//! let account: Option<String> = args.get("account")?;
//! # let _ = (chat, limit, account);
//! # Ok(())
//! # }
//! ```
//!
//! or deserialize the whole set into a struct with `#[derive(Deserialize)]`
//! via [`Args::parse`].

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::tool::ToolError;

/// Validated arguments of one tool call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Args {
    values: Map<String, Value>,
}

impl Args {
    /// Wraps an already validated argument map.
    #[must_use]
    pub fn from_validated(values: Map<String, Value>) -> Self {
        Self { values }
    }

    /// Deserializes one parameter.
    ///
    /// # Errors
    ///
    /// Fails when the tool does not declare `name` or when `T` does not match
    /// the declared type. Both indicate a bug in the handler, not bad input.
    pub fn get<T: DeserializeOwned>(&self, name: &str) -> Result<T, ToolError> {
        let value = self.values.get(name).ok_or_else(|| {
            ToolError::internal(format!("handler asked for undeclared argument '{name}'"))
        })?;
        T::deserialize(value).map_err(|e| {
            ToolError::internal(format!("argument '{name}' has an unexpected shape: {e}"))
        })
    }

    /// Deserializes every parameter into a struct.
    ///
    /// # Errors
    ///
    /// Fails when the struct does not match the tool's schema.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, ToolError> {
        T::deserialize(&Value::Object(self.values.clone()))
            .map_err(|e| ToolError::internal(format!("arguments have an unexpected shape: {e}")))
    }

    /// Raw validated value of a parameter.
    #[must_use]
    pub fn raw(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    /// Whether the parameter is `null` (or undeclared).
    #[must_use]
    pub fn is_null(&self, name: &str) -> bool {
        self.values.get(name).is_none_or(Value::is_null)
    }

    /// The full validated map, in schema order.
    #[must_use]
    pub fn as_map(&self) -> &Map<String, Value> {
        &self.values
    }

    /// Consumes the arguments, returning the validated map.
    #[must_use]
    pub fn into_map(self) -> Map<String, Value> {
        self.values
    }
}

/// A chat, user or channel reference: parameters that accept an integer or a
/// string.
///
/// Strings are kept as given; `"123"` stays a string here, so resolution
/// rules (numeric strings, `@username`, `t.me` links, topic suffixes) belong
/// to the resolver, not to parsing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatRef {
    /// Numeric id (user id, basic group id, or `-100...` channel id).
    Id(i64),
    /// Username, phone, link, alias or any other textual reference.
    Name(String),
}

impl fmt::Display for ChatRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => write!(f, "{id}"),
            Self::Name(name) => f.write_str(name),
        }
    }
}

impl From<i64> for ChatRef {
    fn from(id: i64) -> Self {
        Self::Id(id)
    }
}

impl From<&str> for ChatRef {
    fn from(name: &str) -> Self {
        Self::Name(name.to_owned())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn args(value: Value) -> Args {
        let Value::Object(map) = value else {
            unreachable!("test arguments must be an object")
        };
        Args::from_validated(map)
    }

    #[test]
    fn typed_access() {
        let a = args(json!({"chat_id": "@me", "limit": 20, "account": null, "ids": [1, "x"]}));
        assert_eq!(a.get::<ChatRef>("chat_id").unwrap(), ChatRef::from("@me"));
        assert_eq!(a.get::<i64>("limit").unwrap(), 20);
        assert_eq!(a.get::<Option<String>>("account").unwrap(), None);
        assert_eq!(
            a.get::<Vec<ChatRef>>("ids").unwrap(),
            vec![ChatRef::Id(1), ChatRef::from("x")]
        );
        assert!(a.is_null("account"));
        assert!(a.get::<i64>("missing").is_err());
        assert!(a.get::<String>("limit").is_err());
    }

    #[test]
    fn struct_parsing() {
        #[derive(Deserialize)]
        struct Params {
            chat_id: ChatRef,
            limit: i64,
            account: Option<String>,
        }
        let a = args(json!({"chat_id": -100_123, "limit": 5, "account": "work"}));
        let p: Params = a.parse().unwrap();
        assert_eq!(p.chat_id, ChatRef::Id(-100_123));
        assert_eq!(p.limit, 5);
        assert_eq!(p.account.as_deref(), Some("work"));
    }
}
