//! Tool argument validation.
//!
//! Arguments are checked in two steps:
//!
//! 1. JSON pre-parsing: for every known field whose type is not plain `str`,
//!    a string value is parsed as JSON; the parsed value replaces the string
//!    only when it is a list, an object or `null`.
//! 2. Lax validation against the tool's argument schema. Unknown keys are
//!    ignored, missing optional fields take their defaults, numeric and
//!    boolean strings are coerced, and unions pick the most exact match
//!    (ties go to the first member).
//!
//! On failure the call returns `Error executing tool <name>: <errors>`, where
//! the error text lists every failing argument path with what was expected and
//! the JSON type that was sent. `tests/fixtures/validation_golden.json` pins
//! that text.
//!
//! Integers outside the `i64` range are rejected (`int_parsing_size`), and
//! non-finite floats (`"inf"`, `"nan"`) are rejected with `finite_number`.

use std::fmt::Write as _;

use serde_json::{Map, Number, Value};

use crate::reprfmt;
use crate::schema::{ObjectSchema, ParamType};

/// One step of an error location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocItem {
    /// Object key.
    Key(String),
    /// List index.
    Index(usize),
    /// The union member that was tried; not part of the path shown to clients.
    Branch(String),
}

/// Kind of validation failure, named after its error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    /// `missing`
    Missing,
    /// `int_type`
    IntType,
    /// `int_parsing`
    IntParsing,
    /// `int_from_float`
    IntFromFloat,
    /// `int_parsing_size`
    IntParsingSize,
    /// `string_type`
    StringType,
    /// `bool_type`
    BoolType,
    /// `bool_parsing`
    BoolParsing,
    /// `float_type`
    FloatType,
    /// `float_parsing`
    FloatParsing,
    /// `finite_number`
    FiniteNumber,
    /// `list_type`
    ListType,
    /// `dict_type`
    DictType,
    /// `literal_error`, carrying the rendered list of expected values.
    Literal(String),
}

impl ErrorKind {
    /// Error code shown as `type=` in the error text.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::IntType => "int_type",
            Self::IntParsing => "int_parsing",
            Self::IntFromFloat => "int_from_float",
            Self::IntParsingSize => "int_parsing_size",
            Self::StringType => "string_type",
            Self::BoolType => "bool_type",
            Self::BoolParsing => "bool_parsing",
            Self::FloatType => "float_type",
            Self::FloatParsing => "float_parsing",
            Self::FiniteNumber => "finite_number",
            Self::ListType => "list_type",
            Self::DictType => "dict_type",
            Self::Literal(_) => "literal_error",
        }
    }

    /// Human-readable message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Missing => "Field required".to_owned(),
            Self::IntType => "Input should be a valid integer".to_owned(),
            Self::IntParsing => {
                "Input should be a valid integer, unable to parse string as an integer".to_owned()
            }
            Self::IntFromFloat => {
                "Input should be a valid integer, got a number with a fractional part".to_owned()
            }
            Self::IntParsingSize => {
                "Unable to parse input string as an integer, exceeded maximum size".to_owned()
            }
            Self::StringType => "Input should be a valid string".to_owned(),
            Self::BoolType => "Input should be a valid boolean".to_owned(),
            Self::BoolParsing => {
                "Input should be a valid boolean, unable to interpret input".to_owned()
            }
            Self::FloatType => "Input should be a valid number".to_owned(),
            Self::FloatParsing => {
                "Input should be a valid number, unable to parse string as a number".to_owned()
            }
            Self::FiniteNumber => "Input should be a finite number".to_owned(),
            Self::ListType => "Input should be a valid array".to_owned(),
            Self::DictType => "Input should be a valid object".to_owned(),
            Self::Literal(expected) => format!("Input should be {expected}"),
        }
    }
}

/// A single failed location.
#[derive(Debug, Clone, PartialEq)]
pub struct LineError {
    /// Path from the arguments object to the failing value.
    pub loc: Vec<LocItem>,
    /// What went wrong.
    pub kind: ErrorKind,
    /// The offending input value.
    pub input: Value,
}

impl LineError {
    fn new(kind: ErrorKind, input: &Value) -> Self {
        Self {
            loc: Vec::new(),
            kind,
            input: input.clone(),
        }
    }

    fn prefixed(mut self, item: LocItem) -> Self {
        self.loc.insert(0, item);
        self
    }
}

/// All failures for one validation call; `Display` renders the error text
/// returned to clients.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationError {
    /// Model title, e.g. `send_messageArguments`.
    pub title: String,
    /// Individual failures, in the order they were found.
    pub errors: Vec<LineError>,
}

impl ValidationError {
    /// The tool name: the schema title without its `Arguments` suffix.
    fn tool(&self) -> &str {
        self.title.strip_suffix("Arguments").unwrap_or(&self.title)
    }
}

/// `chat_id`, `items[0].name`; union members are left out.
fn render_path(loc: &[LocItem]) -> String {
    let mut out = String::new();
    for item in loc {
        match item {
            LocItem::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(key);
            }
            LocItem::Index(index) => {
                let _ = write!(out, "[{index}]");
            }
            LocItem::Branch(_) => {}
        }
    }
    if out.is_empty() {
        out.push_str("arguments");
    }
    out
}

/// The JSON type of `value`, with its article.
fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(n) if n.is_f64() => "a number",
        Value::Number(_) => "an integer",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

const SHOULD_BE: &str = "Input should be ";

impl std::fmt::Display for ValidationError {
    /// One line per argument path. The members of a failed union share a path and are joined
    /// with "or", each cut to its first clause; the sent value's JSON type follows unless the
    /// argument is missing.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut lines: Vec<(String, Vec<String>, Option<&'static str>)> = Vec::new();
        for error in &self.errors {
            let path = render_path(&error.loc);
            let message = error.kind.message();
            let got = (error.kind != ErrorKind::Missing).then(|| json_type(&error.input));
            match lines.last_mut() {
                Some((last, messages, _)) if *last == path => {
                    if !messages.contains(&message) {
                        messages.push(message);
                    }
                }
                _ => lines.push((path, vec![message], got)),
            }
        }
        write!(f, "Invalid arguments for {}:", self.tool())?;
        for (path, messages, got) in &lines {
            write!(f, "\n  {path}: ")?;
            let many = messages.len() > 1;
            let messages: Vec<&str> = messages
                .iter()
                .map(|m| {
                    if many {
                        m.split(", ").next().unwrap_or(m)
                    } else {
                        m.as_str()
                    }
                })
                .collect();
            let shared = messages.iter().all(|m| m.starts_with(SHOULD_BE));
            for (i, message) in messages.iter().enumerate() {
                if i > 0 {
                    f.write_str(" or ")?;
                }
                let text = if shared && i > 0 {
                    message.strip_prefix(SHOULD_BE).unwrap_or(message)
                } else {
                    message
                };
                f.write_str(text)?;
            }
            if let Some(got) = got {
                write!(f, " (got {got})")?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for ValidationError {}

/// How closely an input matched its type; used to pick a union member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Exactness {
    Lax,
    Strict,
    Exact,
}

/// Validates `arguments` against a compiled tool schema.
///
/// Returns the validated arguments: every declared field is present (absent
/// optional fields carry their defaults), values are coerced to their
/// declared types and unknown keys are dropped.
///
/// # Errors
///
/// Returns a [`ValidationError`] listing every failing location.
pub fn validate_arguments(
    schema: &ObjectSchema,
    arguments: &Map<String, Value>,
) -> Result<Map<String, Value>, ValidationError> {
    let input = pre_parse_json(schema, arguments);
    let mut exactness = Exactness::Exact;
    validate_fields(schema, &input, &mut exactness).map_err(|errors| ValidationError {
        title: schema.title.clone(),
        errors,
    })
}

/// Decodes JSON passed inside string values for non-`str` fields.
fn pre_parse_json(schema: &ObjectSchema, arguments: &Map<String, Value>) -> Map<String, Value> {
    let mut out = arguments.clone();
    for (key, value) in &mut out {
        let Some(field) = schema.field(key) else {
            continue;
        };
        if field.plain_str {
            continue;
        }
        if let Value::String(raw) = value
            && let Ok(parsed) = serde_json::from_str::<Value>(raw)
            && matches!(parsed, Value::Array(_) | Value::Object(_) | Value::Null)
        {
            *value = parsed;
        }
    }
    out
}

fn validate_fields(
    schema: &ObjectSchema,
    input: &Map<String, Value>,
    exactness: &mut Exactness,
) -> Result<Map<String, Value>, Vec<LineError>> {
    let mut out = Map::new();
    let mut errors = Vec::new();
    for field in &schema.fields {
        match input.get(&field.name) {
            Some(value) => match validate_value(&field.ty, value, exactness) {
                Ok(validated) => {
                    out.insert(field.name.clone(), validated);
                }
                Err(field_errors) => errors.extend(
                    field_errors
                        .into_iter()
                        .map(|e| e.prefixed(LocItem::Key(field.name.clone()))),
                ),
            },
            None => match &field.default {
                Some(default) => {
                    out.insert(field.name.clone(), default.clone());
                }
                None => errors.push(
                    LineError::new(ErrorKind::Missing, &Value::Object(input.clone()))
                        .prefixed(LocItem::Key(field.name.clone())),
                ),
            },
        }
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

fn floor(exactness: &mut Exactness, level: Exactness) {
    if level < *exactness {
        *exactness = level;
    }
}

fn validate_value(
    ty: &ParamType,
    input: &Value,
    exactness: &mut Exactness,
) -> Result<Value, Vec<LineError>> {
    let single = |kind: ErrorKind| vec![LineError::new(kind, input)];
    match ty {
        ParamType::Any => Ok(input.clone()),
        ParamType::Int => validate_int(input, exactness).map_err(single),
        ParamType::Float => validate_float(input, exactness).map_err(single),
        ParamType::Bool => validate_bool(input, exactness).map_err(single),
        ParamType::Str => match input {
            Value::String(_) => Ok(input.clone()),
            _ => Err(single(ErrorKind::StringType)),
        },
        ParamType::Dict => match input {
            Value::Object(_) => Ok(input.clone()),
            _ => Err(single(ErrorKind::DictType)),
        },
        ParamType::Literal(values) => match input {
            Value::String(s) if values.iter().any(|v| v == s) => Ok(input.clone()),
            _ => Err(single(ErrorKind::Literal(expected_literals(values)))),
        },
        ParamType::Nullable(inner) => match input {
            Value::Null => Ok(Value::Null),
            _ => validate_value(inner, input, exactness),
        },
        ParamType::List(item) => {
            let Value::Array(items) = input else {
                return Err(single(ErrorKind::ListType));
            };
            let mut out = Vec::with_capacity(items.len());
            let mut errors = Vec::new();
            for (index, value) in items.iter().enumerate() {
                match validate_value(item, value, exactness) {
                    Ok(validated) => out.push(validated),
                    Err(item_errors) => errors.extend(
                        item_errors
                            .into_iter()
                            .map(|e| e.prefixed(LocItem::Index(index))),
                    ),
                }
            }
            if errors.is_empty() {
                Ok(Value::Array(out))
            } else {
                Err(errors)
            }
        }
        ParamType::TypedDict(object) => {
            let Value::Object(map) = input else {
                return Err(single(ErrorKind::DictType));
            };
            validate_fields(object, map, exactness).map(Value::Object)
        }
        ParamType::Union(choices) => validate_union(choices, input, exactness),
    }
}

/// Union validation: one lax pass over the members; an exact
/// match returns at once, otherwise the most exact success wins and ties go
/// to the earliest member. Errors are only reported when nothing matched.
fn validate_union(
    choices: &[ParamType],
    input: &Value,
    exactness: &mut Exactness,
) -> Result<Value, Vec<LineError>> {
    let mut best: Option<(Value, Exactness)> = None;
    let mut errors = Vec::new();
    for choice in choices {
        let mut choice_exactness = Exactness::Exact;
        match validate_value(choice, input, &mut choice_exactness) {
            Ok(value) => {
                if choice_exactness == Exactness::Exact {
                    return Ok(value);
                }
                if best.as_ref().is_none_or(|(_, e)| *e < choice_exactness) {
                    best = Some((value, choice_exactness));
                }
            }
            Err(choice_errors) => {
                if best.is_none() {
                    let label = choice.label();
                    errors.extend(
                        choice_errors
                            .into_iter()
                            .map(|e| e.prefixed(LocItem::Branch(label.clone()))),
                    );
                }
            }
        }
    }
    match best {
        Some((value, level)) => {
            floor(exactness, level);
            Ok(value)
        }
        None => Err(errors),
    }
}

fn expected_literals(values: &[String]) -> String {
    let quoted: Vec<String> = values.iter().map(|v| reprfmt::str_repr(v)).collect();
    match quoted.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    }
}

/// Bounds of `i64` as `f64`: `-2^63` is exact, `2^63` is the first value
/// past the top.
const I64_MIN_F: f64 = -9_223_372_036_854_775_808.0;
const I64_END_F: f64 = 9_223_372_036_854_775_808.0;

fn float_to_int(f: f64) -> Result<i64, ErrorKind> {
    if !f.is_finite() {
        return Err(ErrorKind::FiniteNumber);
    }
    if f.fract() != 0.0 {
        return Err(ErrorKind::IntFromFloat);
    }
    if !(I64_MIN_F..I64_END_F).contains(&f) {
        return Err(ErrorKind::IntParsingSize);
    }
    // In range and integral, so the conversion is exact.
    #[allow(clippy::cast_possible_truncation)]
    Ok(f as i64)
}

fn validate_int(input: &Value, exactness: &mut Exactness) -> Result<Value, ErrorKind> {
    match input {
        Value::Number(n) => {
            if n.is_i64() {
                Ok(input.clone())
            } else if n.is_u64() {
                Err(ErrorKind::IntParsingSize)
            } else {
                let i = float_to_int(n.as_f64().unwrap_or(f64::NAN))?;
                floor(exactness, Exactness::Lax);
                Ok(Value::from(i))
            }
        }
        Value::Bool(b) => {
            floor(exactness, Exactness::Lax);
            Ok(Value::from(i64::from(*b)))
        }
        Value::String(s) => {
            let i = parse_int_str(s)?;
            floor(exactness, Exactness::Lax);
            Ok(Value::from(i))
        }
        _ => Err(ErrorKind::IntType),
    }
}

/// String-to-int rule: surrounding whitespace is ignored, an
/// optional sign, ASCII digits with single underscores between them, and an
/// optional fractional part made only of zeros (`"1.00"`).
fn parse_int_str(raw: &str) -> Result<i64, ErrorKind> {
    let s = raw.trim();
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, s.get(1..).unwrap_or_default()),
        Some(b'+') => (false, s.get(1..).unwrap_or_default()),
        _ => (false, s),
    };
    let (int_part, frac_part) = match body.split_once('.') {
        Some((int_part, frac)) => (int_part, Some(frac)),
        None => (body, None),
    };
    if let Some(frac) = frac_part
        && (frac.is_empty() || !frac.bytes().all(|b| b == b'0'))
    {
        return Err(ErrorKind::IntParsing);
    }
    let valid_digits = !int_part.is_empty()
        && int_part
            .split('_')
            .all(|group| !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit()));
    if !valid_digits {
        return Err(ErrorKind::IntParsing);
    }
    let digits: String = int_part.chars().filter(|c| *c != '_').collect();
    let signed = if negative {
        format!("-{digits}")
    } else {
        digits
    };
    signed.parse::<i64>().map_err(|_| ErrorKind::IntParsingSize)
}

fn finite_number(f: f64) -> Result<Value, ErrorKind> {
    Number::from_f64(f)
        .map(Value::Number)
        .ok_or(ErrorKind::FiniteNumber)
}

#[allow(clippy::cast_precision_loss)]
fn validate_float(input: &Value, exactness: &mut Exactness) -> Result<Value, ErrorKind> {
    match input {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                floor(exactness, Exactness::Strict);
                finite_number(i as f64)
            } else if let Some(u) = n.as_u64() {
                floor(exactness, Exactness::Strict);
                finite_number(u as f64)
            } else {
                finite_number(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        Value::Bool(b) => {
            floor(exactness, Exactness::Lax);
            Ok(Value::from(if *b { 1.0 } else { 0.0 }))
        }
        Value::String(s) => {
            let cleaned: String = s.trim().chars().filter(|c| *c != '_').collect();
            let f = cleaned
                .parse::<f64>()
                .map_err(|_| ErrorKind::FloatParsing)?;
            floor(exactness, Exactness::Lax);
            finite_number(f)
        }
        _ => Err(ErrorKind::FloatType),
    }
}

fn validate_bool(input: &Value, exactness: &mut Exactness) -> Result<Value, ErrorKind> {
    match input {
        Value::Bool(_) => Ok(input.clone()),
        Value::Number(n) => {
            let parsed = if let Some(i) = n.as_i64() {
                match i {
                    0 => Ok(false),
                    1 => Ok(true),
                    _ => Err(ErrorKind::BoolParsing),
                }
            } else if n.is_u64() {
                Err(ErrorKind::BoolParsing)
            } else {
                // Floats that convert exactly to an i64 are judged like
                // ints; anything else is not a boolean at all.
                match n.as_f64().map(float_to_int) {
                    Some(Ok(0)) => Ok(false),
                    Some(Ok(1)) => Ok(true),
                    Some(Ok(_)) => Err(ErrorKind::BoolParsing),
                    _ => Err(ErrorKind::BoolType),
                }
            }?;
            floor(exactness, Exactness::Lax);
            Ok(Value::Bool(parsed))
        }
        Value::String(s) => {
            let parsed = match s.to_lowercase().as_str() {
                "0" | "off" | "f" | "false" | "n" | "no" => false,
                "1" | "on" | "t" | "true" | "y" | "yes" => true,
                _ => return Err(ErrorKind::BoolParsing),
            };
            floor(exactness, Exactness::Lax);
            Ok(Value::Bool(parsed))
        }
        _ => Err(ErrorKind::BoolType),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn int_strings_parse_leniently() {
        assert_eq!(parse_int_str(" 12 "), Ok(12));
        assert_eq!(parse_int_str("1_000"), Ok(1000));
        assert_eq!(parse_int_str("-1_000"), Ok(-1000));
        assert_eq!(parse_int_str("+5"), Ok(5));
        assert_eq!(parse_int_str("1.00"), Ok(1));
        assert_eq!(parse_int_str("-0"), Ok(0));
        for bad in [
            "1.", ".0", "_1", "1__0", "1_", "1.5", "1e3", "0x10", "--1", "", "1 2",
        ] {
            assert_eq!(parse_int_str(bad), Err(ErrorKind::IntParsing), "{bad:?}");
        }
        assert_eq!(
            parse_int_str("9223372036854775808"),
            Err(ErrorKind::IntParsingSize)
        );
    }

    #[test]
    fn floats_to_int() {
        assert_eq!(float_to_int(2.0), Ok(2));
        assert_eq!(float_to_int(-0.0), Ok(0));
        assert_eq!(float_to_int(1.5), Err(ErrorKind::IntFromFloat));
        assert_eq!(float_to_int(9.3e18), Err(ErrorKind::IntParsingSize));
        assert_eq!(float_to_int(9.2e18), Ok(9_200_000_000_000_000_000));
    }

    #[test]
    fn literal_lists_read_naturally() {
        assert_eq!(expected_literals(&["a".to_owned()]), "'a'");
        assert_eq!(
            expected_literals(&["a".to_owned(), "b".to_owned(), "c".to_owned()]),
            "'a', 'b' or 'c'"
        );
    }

    #[test]
    fn union_prefers_exact_match() {
        let ty = ParamType::Union(vec![ParamType::Int, ParamType::Str]);
        let mut e = Exactness::Exact;
        assert_eq!(validate_value(&ty, &json!("12"), &mut e), Ok(json!("12")));
        assert_eq!(validate_value(&ty, &json!(true), &mut e), Ok(json!(1)));
        assert_eq!(e, Exactness::Lax);
    }
}
