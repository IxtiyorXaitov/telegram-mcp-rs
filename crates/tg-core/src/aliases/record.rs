//! Alias records as the aliases file stores them.

use std::fmt::Write as _;

use indexmap::IndexMap;
use serde_json::{Map, Number, Value};

use super::key::alias_key;
use crate::{sanitize, strconv, unicode};

/// One saved alias: the JSON object stored under its key.
///
/// Rows in an existing file may carry keys this code does not know about, in any order. The
/// record keeps the whole object, so a load/save cycle preserves them byte for byte; the
/// accessors read the known fields.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AliasRecord {
    fields: Map<String, Value>,
}

/// Saved aliases by key, in file order.
pub type Aliases = IndexMap<String, AliasRecord>;

impl AliasRecord {
    /// A record holding only `{"id": id}`, which is what saving a bare id writes.
    #[must_use]
    pub fn from_id(id: i64) -> Self {
        let mut fields = Map::new();
        fields.insert("id".to_owned(), Value::from(id));
        Self { fields }
    }

    /// A record with all three known fields, in the order a loaded legacy row has them.
    #[must_use]
    pub fn new(id: i64, name: Option<&str>, account: Option<&str>) -> Self {
        let mut record = Self::from_id(id);
        record
            .fields
            .insert("name".to_owned(), name.map_or(Value::Null, Value::from));
        record.fields.insert(
            "account".to_owned(),
            account.map_or(Value::Null, Value::from),
        );
        record
    }

    /// Wraps an arbitrary JSON object, as a caller building a row by hand would.
    #[must_use]
    pub fn from_fields(fields: Map<String, Value>) -> Self {
        Self { fields }
    }

    /// The stored object.
    #[must_use]
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// Mutable access to the stored object.
    pub fn fields_mut(&mut self) -> &mut Map<String, Value> {
        &mut self.fields
    }

    /// The chat ID. Loaded records always have one; a hand-built record without a usable
    /// `id` reports 0.
    #[must_use]
    pub fn id(&self) -> i64 {
        self.fields.get("id").and_then(Value::as_i64).unwrap_or(0)
    }

    /// The display name saved with the alias, if it is a string.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.fields.get("name").and_then(Value::as_str)
    }

    /// The raw `name` value (`null` when absent), as the ask-the-user payload reports it.
    #[must_use]
    pub fn name_value(&self) -> Value {
        self.fields.get("name").cloned().unwrap_or(Value::Null)
    }

    /// The account label the alias belongs to, if it is a string.
    #[must_use]
    pub fn account(&self) -> Option<&str> {
        self.fields.get("account").and_then(Value::as_str)
    }
}

/// Integer form of a JSON value: booleans give 0/1, numbers are truncated toward zero and
/// strings are parsed with [`strconv::parse_int`]. `None` for null, arrays, objects,
/// unparsable strings and anything outside `i64` (no chat ID is that large).
fn int_text(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => number_to_int(n),
        Value::String(s) => strconv::parse_int(s).and_then(|v| v.as_i64()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

fn number_to_int(n: &Number) -> Option<i64> {
    if let Some(v) = n.as_i64() {
        return Some(v);
    }
    if n.is_u64() {
        return None;
    }
    let f = n.as_f64()?.trunc();
    // Exclusive upper bound: 2^63 itself does not fit.
    #[allow(clippy::cast_precision_loss)]
    let in_range = f.is_finite() && f >= i64::MIN as f64 && f < -(i64::MIN as f64);
    #[allow(clippy::cast_possible_truncation)]
    in_range.then_some(f as i64)
}

/// Whether a JSON value counts as set: false for null, `false`, zero, and empty strings,
/// arrays and objects.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Text form of a JSON value: a string as is, anything else as [`repr_form`] writes it.
pub(super) fn str_form(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => repr_form(other),
    }
}

/// Debug-style text of a JSON value: `None`, `True`/`False`, numbers, quoted strings, and
/// `[a, b]` / `{'k': v}` for containers.
fn repr_form(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(v), _) => v.to_string(),
            (None, Some(v)) => v.to_string(),
            (None, None) => strconv::float_repr(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => repr_str(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(repr_form).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", repr_str(k), repr_form(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// A quoted string literal: single quotes unless the text contains `'` and no `"`; the
/// backslash, the quote, `\n`, `\r` and `\t` are escaped, and control, format and non-space
/// whitespace characters become `\xNN`, `\uNNNN` or `\UNNNNNNNN`. Names never reach this path
/// in practice.
fn repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if unicode::is_control_or_format(c) || (strconv::is_space(c) && c != ' ') => {
                let cp = u32::from(c);
                if cp < 0x100 {
                    let _ = write!(out, "\\x{cp:02x}");
                } else if cp < 0x10000 {
                    let _ = write!(out, "\\u{cp:04x}");
                } else {
                    let _ = write!(out, "\\U{cp:08x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Turns the parsed aliases file into records.
///
/// Legacy `{alias: id}` rows become `{"id": id, "name": null, "account": null}`; the id goes
/// through `int_text` and a row whose id cannot be converted is skipped; a truthy
/// name is sanitized as a display name, anything else becomes `null`; a missing `account` is
/// added as `null`. Keys are normalised with [`alias_key`]; when two keys collide the later row
/// wins but keeps the first position.
#[must_use]
pub fn records_from_json(raw: &Map<String, Value>) -> Aliases {
    let mut records = Aliases::new();
    for (alias, value) in raw {
        let mut fields = match value {
            Value::Object(map) => map.clone(),
            other => {
                let mut m = Map::new();
                m.insert("id".to_owned(), other.clone());
                m
            }
        };
        let Some(id) = fields.get("id").and_then(int_text) else {
            continue;
        };
        fields.insert("id".to_owned(), Value::from(id));
        let name = match fields.get("name") {
            Some(v) if truthy(v) => Value::String(sanitize::sanitize_name(&str_form(v))),
            _ => Value::Null,
        };
        fields.insert("name".to_owned(), name);
        if !fields.contains_key("account") {
            fields.insert("account".to_owned(), Value::Null);
        }
        records.insert(alias_key(alias), AliasRecord { fields });
    }
    records
}

/// The object `save_aliases` writes: every key re-normalised, values as stored.
#[must_use]
pub fn records_to_json(aliases: &Aliases) -> Map<String, Value> {
    let mut payload = Map::new();
    for (alias, record) in aliases {
        payload.insert(alias_key(alias), Value::Object(record.fields.clone()));
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(v: &Value) -> Aliases {
        records_from_json(v.as_object().unwrap())
    }

    #[test]
    fn legacy_and_bad_rows() {
        let r = parse(&json!({
            "ok": 5,
            "bad": {"id": "not-an-int"},
            "Str": " 1_0 ",
            "f": 2.9,
            "neg": -2.9,
            "t": true,
            "n": null,
            "l": [1],
            "nokey": {"name": "x"},
            "huge": 18_446_744_073_709_551_615_u64,
            "bigf": 1e300,
        }));
        let ids: Vec<(&str, i64)> = r.iter().map(|(k, v)| (k.as_str(), v.id())).collect();
        assert_eq!(
            ids,
            [("ok", 5), ("str", 10), ("f", 2), ("neg", -2), ("t", 1)]
        );
        assert_eq!(
            Value::Object(r["ok"].fields().clone()),
            json!({"id": 5, "name": null, "account": null})
        );
    }

    #[test]
    fn names_and_order() {
        let r = parse(&json!({
            "a": {"account": "w", "name": 42, "x": 1, "id": "7"},
            "b": {"id": 1, "name": ""},
            "c": {"id": 1, "name": [1, "a'b", null, true, 1.5]},
            "d": {"id": 1, "name": {"k": "v\n"}},
            "e": {"id": 1, "name": "  Ann\n\nLee  "},
        }));
        assert_eq!(
            Value::Object(r["a"].fields().clone()).to_string(),
            r#"{"account":"w","name":"42","x":1,"id":7}"#
        );
        assert_eq!(r["a"].account(), Some("w"));
        assert_eq!(r["b"].name(), None);
        assert_eq!(r["c"].name(), Some("[1, \"a'b\", None, True, 1.5]"));
        assert_eq!(r["d"].name(), Some("{'k': 'v\\n'}"));
        assert_eq!(r["e"].name(), Some("Ann Lee"));
        assert_eq!(r["e"].name_value(), json!("Ann Lee"));
    }

    #[test]
    fn colliding_keys_keep_first_position() {
        let r = parse(&json!({"A": 1, "b": 2, "@a": 3}));
        let ids: Vec<(&str, i64)> = r.iter().map(|(k, v)| (k.as_str(), v.id())).collect();
        assert_eq!(ids, [("a", 3), ("b", 2)]);
    }

    #[test]
    fn constructors() {
        assert_eq!(AliasRecord::from_id(3).name(), None);
        let r = AliasRecord::new(3, Some("N"), None);
        assert_eq!((r.id(), r.name(), r.account()), (3, Some("N"), None));
        assert_eq!(AliasRecord::default().id(), 0);
        let mut r = AliasRecord::from_fields(Map::new());
        r.fields_mut().insert("id".into(), json!(9));
        assert_eq!(r.id(), 9);
        let mut aliases = Aliases::new();
        aliases.insert("@Работа".into(), AliasRecord::from_id(-100));
        assert_eq!(
            Value::Object(records_to_json(&aliases)).to_string(),
            r#"{"работа":{"id":-100}}"#
        );
        assert_eq!(repr_str("a\"'"), "'a\"\\''");
        assert_eq!(
            repr_str("\u{200b}\u{1}\u{e0001}"),
            "'\\u200b\\x01\\U000e0001'"
        );
    }
}
