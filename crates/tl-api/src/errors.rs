//! RPC error classification: maps an `rpc_error` code and message to an error class.
//!
//! Lookup order:
//! 1. exact match of `message.to_uppercase()` against names without captures (last row wins);
//! 2. the first capture row whose pattern `PREFIX(\d+)SUFFIX` matches at the start of the message;
//! 3. a base class from `abs(code)`.

/// Numeric capture of an error name (`FLOOD_WAIT_X`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capture {
    /// Text before the number (`FLOOD_WAIT_`).
    pub prefix: &'static str,
    /// Text after the number (`_MISSING`, `MIN` or empty).
    pub suffix: &'static str,
    /// Attribute name for the number (`seconds`, `new_dc`, ...).
    pub field: &'static str,
}

/// One row of `errors.csv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorSpec {
    /// Name as in the csv (`FLOOD_WAIT_X`).
    pub name: &'static str,
    /// Error class name (`FloodWaitError`).
    pub class_name: &'static str,
    /// Known codes; the first decides the base class.
    pub codes: &'static [i32],
    /// Numeric capture, if any.
    pub capture: Option<Capture>,
    /// Human description (may contain `{field}`).
    pub description: &'static str,
}

include!("errors_generated.rs");

/// Result of classifying an `rpc_error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classified {
    /// Matched row, if any.
    pub spec: Option<&'static ErrorSpec>,
    /// Error class name (row class or base class such as `BadRequestError`).
    pub class_name: &'static str,
    /// Captured number.
    pub value: Option<u32>,
}

impl Classified {
    /// Error text: the description with the captured number filled in (or
    /// `RPCError {code}: {message}`), followed by ` (caused by {caused_by})`. `caused_by` is the
    /// request chain with wrappers outside (`InvokeWithLayerRequest(GetConfigRequest)`).
    #[must_use]
    pub fn display(&self, code: i32, message: &str, caused_by: &str) -> String {
        let head = match (self.spec, self.value) {
            (Some(spec), Some(v)) => match spec.capture {
                Some(cap) => spec
                    .description
                    .replace(&format!("{{{}}}", cap.field), &v.to_string()),
                None => spec.description.to_owned(),
            },
            (Some(spec), None) => spec.description.to_owned(),
            (None, _) => format!("RPCError {code}: {message}"),
        };
        format!("{head} (caused by {caused_by})")
    }
}

/// Base class for a code, by absolute value.
#[must_use]
pub fn base_class_name(code: i32) -> Option<&'static str> {
    Some(match code.unsigned_abs() {
        303 => "InvalidDCError",
        400 => "BadRequestError",
        401 => "UnauthorizedError",
        403 => "ForbiddenError",
        404 => "NotFoundError",
        406 => "AuthKeyError",
        420 => "FloodError",
        500 => "ServerError",
        503 => "TimedOutError",
        _ => return None,
    })
}

fn match_capture(cap: &Capture, message: &str) -> Option<u32> {
    let rest = message.strip_prefix(cap.prefix)?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let (num, tail) = rest.split_at(digits);
    if !tail.starts_with(cap.suffix) {
        return None;
    }
    // The number may exceed u32; saturate instead of failing.
    Some(num.parse::<u32>().unwrap_or(u32::MAX))
}

/// Rows sharing a class name (`TIMEOUT`, `Timeout`) all resolve to the last row with that name.
fn last_definition(spec: &'static ErrorSpec) -> &'static ErrorSpec {
    ERRORS
        .iter()
        .rev()
        .find(|e| e.class_name == spec.class_name)
        .unwrap_or(spec)
}

/// Classifies an error (see the module docs for the lookup order).
#[must_use]
pub fn classify(code: i32, message: &str) -> Classified {
    let upper = message.to_uppercase();
    if let Some(spec) = ERRORS
        .iter()
        .rev()
        .find(|e| e.capture.is_none() && e.name == upper)
    {
        let spec = last_definition(spec);
        return Classified {
            spec: Some(spec),
            class_name: spec.class_name,
            value: None,
        };
    }
    for spec in ERRORS {
        if let Some(cap) = &spec.capture
            && let Some(value) = match_capture(cap, message)
        {
            let spec = last_definition(spec);
            return Classified {
                spec: Some(spec),
                class_name: spec.class_name,
                value: Some(value),
            };
        }
    }
    Classified {
        spec: None,
        class_name: base_class_name(code).unwrap_or("RPCError"),
        value: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_rules() {
        let c = classify(420, "FLOOD_WAIT_17");
        assert_eq!((c.class_name, c.value), ("FloodWaitError", Some(17)));
        assert_eq!(
            c.spec.and_then(|s| s.capture).map(|c| c.field),
            Some("seconds")
        );
        let c = classify(400, "FILE_PART_3_MISSING");
        assert_eq!((c.class_name, c.value), ("FilePartMissingError", Some(3)));
        let c = classify(303, "PHONE_MIGRATE_4");
        assert_eq!((c.class_name, c.value), ("PhoneMigrateError", Some(4)));
        assert_eq!(classify(-503, "Timeout").class_name, "TimeoutError");
        assert_eq!(classify(400, "SOMETHING_NEW").class_name, "BadRequestError");
        assert_eq!(
            classify(-500, "No workers running").class_name,
            "ServerError"
        );
        assert_eq!(classify(418, "TEAPOT").class_name, "RPCError");
        assert_eq!(
            classify(400, "chat_admin_required").class_name,
            "ChatAdminRequiredError"
        );
    }

    #[test]
    fn fixture_cases() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/errors/rpc_errors.json"
        );
        let text = std::fs::read_to_string(path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut bad = Vec::new();
        for c in v["cases"].as_array().unwrap() {
            if c["is_rpc_error"] != true {
                continue;
            }
            let code = i32::try_from(c["error_code"].as_i64().unwrap()).unwrap();
            let msg = c["error_message"].as_str().unwrap();
            let got = classify(code, msg);
            let want = c["str"].as_str().unwrap();
            let caused_by = want
                .rsplit_once(" (caused by ")
                .map(|(_, r)| r.strip_suffix(')').unwrap())
                .unwrap();
            let s = got.display(code, msg, caused_by);
            if got.class_name != c["class"] || s != c["str"] {
                bad.push(format!("{code} {msg:?}: {} / {s}", got.class_name));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}
