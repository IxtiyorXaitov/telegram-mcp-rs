//! `TELEGRAM_EXPOSED_TOOLS` and `TELEGRAM_TOOL_TIMEOUT_SECONDS`.
//!
//! The exposure mode is a base (`all`, `read-only` or `none`), an optional `+a,b` allowlist and
//! an optional `-x,y` exclusion list. Any mistake stops start-up, because a typo must not
//! silently produce a different tool surface that looks like it worked.

use std::collections::BTreeSet;
use std::fmt;

use super::ConfigError;
use crate::strconv;

const ALLOW_SEPARATOR: char = '+';
const EXCLUDE_SEPARATOR: char = '-';
const HYPHEN_HINT: &str = " Tool names use underscores; '-' starts the exclusion list.";

/// The base of an exposure mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExposedToolsBase {
    /// Every registered tool.
    All,
    /// Tools annotated `readOnlyHint=true`.
    ReadOnly,
    /// Nothing but the `+` allowlist.
    None,
}

impl ExposedToolsBase {
    /// The spelling used in the variable and in messages.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::ReadOnly => "read-only",
            Self::None => "none",
        }
    }
}

impl fmt::Display for ExposedToolsBase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated `TELEGRAM_EXPOSED_TOOLS` value. `Display` gives the normalised form, e.g.
/// `read-only+send_message-get_participants`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExposedToolsMode {
    /// Base mode.
    pub base: ExposedToolsBase,
    /// Names after `+`, in order, duplicates kept.
    pub allowlist: Vec<String>,
    /// Names after `-`, in order, duplicates kept.
    pub exclusions: Vec<String>,
}

impl Default for ExposedToolsMode {
    fn default() -> Self {
        Self {
            base: ExposedToolsBase::All,
            allowlist: Vec::new(),
            exclusions: Vec::new(),
        }
    }
}

impl fmt::Display for ExposedToolsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.base.as_str())?;
        if !self.allowlist.is_empty() {
            write!(f, "{ALLOW_SEPARATOR}{}", self.allowlist.join(","))?;
        }
        if !self.exclusions.is_empty() {
            write!(f, "{EXCLUDE_SEPARATOR}{}", self.exclusions.join(","))?;
        }
        Ok(())
    }
}

/// Tools removed by the base mode (`hidden`) and by the `-` list (`excluded`), in registry
/// order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExposedToolsResult {
    /// Removed because the base does not expose them.
    pub hidden: Vec<String>,
    /// Removed by the exclusion list.
    pub excluded: Vec<String>,
}

/// What [`apply_exposed_tools_mode`] needs to know about a registered tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolExposure<'a> {
    /// Tool name.
    pub name: &'a str,
    /// The tool's `readOnlyHint` annotation.
    pub read_only: bool,
}

/// Comma list; `None` means the separator was absent.
fn split_tool_list(raw: Option<&str>) -> Option<Vec<String>> {
    raw.map(|raw| {
        raw.split(',')
            .map(strconv::strip)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

type SplitValue = (
    Option<ExposedToolsBase>,
    Option<Vec<String>>,
    Option<Vec<String>>,
);

/// Splits a lowercased value into base, `+` list and `-` list. The base is matched as the
/// longest known prefix followed by the end, `+` or `-`, since `read-only` itself has a hyphen.
fn split_value(mode: &str) -> SplitValue {
    let bases = [
        ExposedToolsBase::ReadOnly,
        ExposedToolsBase::None,
        ExposedToolsBase::All,
    ];
    let Some((base, rest)) = bases.iter().find_map(|&base| {
        let rest = mode.strip_prefix(base.as_str())?;
        let ok = rest.is_empty() || rest.starts_with([ALLOW_SEPARATOR, EXCLUDE_SEPARATOR]);
        ok.then_some((base, rest))
    }) else {
        return (None, None, None);
    };
    let mut raw_allowlist = None;
    let mut raw_exclusions = None;
    if let Some(after) = rest.strip_prefix(ALLOW_SEPARATOR) {
        match after.split_once(EXCLUDE_SEPARATOR) {
            Some((allow, excl)) => {
                raw_allowlist = Some(allow);
                raw_exclusions = Some(excl);
            }
            None => raw_allowlist = Some(after),
        }
    } else if let Some(after) = rest.strip_prefix(EXCLUDE_SEPARATOR) {
        raw_exclusions = Some(after);
    }
    (
        Some(base),
        split_tool_list(raw_allowlist),
        split_tool_list(raw_exclusions),
    )
}

/// Parses `TELEGRAM_EXPOSED_TOOLS`. `raw` is the variable's value; pass `None` when it is
/// unset (the default is `all`). Tool names are checked against the registry later, in
/// [`apply_exposed_tools_mode`].
///
/// # Errors
/// [`ConfigError::ExposedTools`] with the start-up message.
pub fn parse_exposed_tools_mode(raw: Option<&str>) -> Result<ExposedToolsMode, ConfigError> {
    let raw = raw.unwrap_or("all");
    let (base, allowlist, exclusions) = split_value(&strconv::lower(strconv::strip(raw)));
    let invalid = format!("Invalid TELEGRAM_EXPOSED_TOOLS '{raw}'.");
    let fail = |msg: String| Err(ConfigError::ExposedTools(msg));
    let Some(base) = base else {
        return fail(format!(
            "{invalid} Expected one of: all, read-only, none+tool,tool."
        ));
    };
    if allowlist.is_some() && base == ExposedToolsBase::All {
        return fail(format!(
            "{invalid} The '{ALLOW_SEPARATOR}tool,tool' allowlist is only valid with \
             read-only or none."
        ));
    }
    if base == ExposedToolsBase::None && allowlist.is_none() {
        return fail(format!(
            "{invalid} 'none' requires a '{ALLOW_SEPARATOR}tool,tool' allowlist."
        ));
    }
    if allowlist.as_ref().is_some_and(Vec::is_empty) {
        return fail(format!(
            "{invalid} The '{ALLOW_SEPARATOR}' allowlist must name at least one tool."
        ));
    }
    let allowlist = allowlist.unwrap_or_default();
    if let Some(exclusions) = &exclusions {
        if base == ExposedToolsBase::None {
            let hint = if allowlist.is_empty() {
                ""
            } else {
                HYPHEN_HINT
            };
            return fail(format!(
                "{invalid} The '{EXCLUDE_SEPARATOR}' exclusion list cannot be used with \
                 none.{hint}"
            ));
        }
        validate_exclusions(&invalid, &allowlist, exclusions)?;
    }
    Ok(ExposedToolsMode {
        base,
        allowlist,
        exclusions: exclusions.unwrap_or_default(),
    })
}

fn validate_exclusions(
    invalid: &str,
    allowlist: &[String],
    exclusions: &[String],
) -> Result<(), ConfigError> {
    let sep = EXCLUDE_SEPARATOR;
    if exclusions.is_empty() {
        return Err(ConfigError::ExposedTools(format!(
            "{invalid} The '{sep}' exclusion list must name at least one tool."
        )));
    }
    if exclusions
        .iter()
        .any(|name| name.contains(ALLOW_SEPARATOR) || name.contains(sep))
    {
        return Err(ConfigError::ExposedTools(format!(
            "{invalid} Use one '{ALLOW_SEPARATOR}' list followed by one '{sep}' list, each \
             comma-separated."
        )));
    }
    let allowed: BTreeSet<&str> = allowlist.iter().map(String::as_str).collect();
    let conflicting: BTreeSet<&str> = exclusions
        .iter()
        .map(String::as_str)
        .filter(|name| allowed.contains(name))
        .collect();
    if !conflicting.is_empty() {
        return Err(ConfigError::ExposedTools(format!(
            "{invalid} Tool(s) both exposed with '{ALLOW_SEPARATOR}' and excluded with \
             '{sep}': {}.",
            join(&conflicting)
        )));
    }
    Ok(())
}

fn join(names: &BTreeSet<&str>) -> String {
    names.iter().copied().collect::<Vec<_>>().join(", ")
}

fn reject_unknown(
    kind: &str,
    names: &[String],
    registered: &BTreeSet<&str>,
    hint: &str,
) -> Result<(), ConfigError> {
    let unknown: BTreeSet<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| !registered.contains(name))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    Err(ConfigError::ExposedTools(format!(
        "Invalid TELEGRAM_EXPOSED_TOOLS {kind}: unknown tool(s) {}.{hint}",
        join(&unknown)
    )))
}

/// Decides which registered tools to remove. `tools` is the full registry in registration
/// order; the caller removes the returned names.
///
/// # Errors
/// [`ConfigError::ExposedTools`] for unknown names, or for excluding a tool the base already
/// hides.
pub fn apply_exposed_tools_mode(
    mode: &ExposedToolsMode,
    tools: &[ToolExposure<'_>],
) -> Result<ExposedToolsResult, ConfigError> {
    if mode.base == ExposedToolsBase::All && mode.exclusions.is_empty() {
        return Ok(ExposedToolsResult::default());
    }
    let registered: BTreeSet<&str> = tools.iter().map(|t| t.name).collect();
    // "read-only+send-message" splits into "+send" and "-message"; point at the hyphen when a
    // "-" list could be the result of one.
    let hint = if mode.exclusions.is_empty() {
        ""
    } else {
        HYPHEN_HINT
    };
    reject_unknown("allowlist", &mode.allowlist, &registered, hint)?;
    reject_unknown("exclusion list", &mode.exclusions, &registered, "")?;

    let allowed: BTreeSet<&str> = mode.allowlist.iter().map(String::as_str).collect();
    let excluded: BTreeSet<&str> = mode.exclusions.iter().map(String::as_str).collect();
    let base_exposes = |tool: &ToolExposure<'_>| match mode.base {
        ExposedToolsBase::All => true,
        _ if allowed.contains(tool.name) => true,
        ExposedToolsBase::None => false,
        ExposedToolsBase::ReadOnly => tool.read_only,
    };

    let mut already_hidden: Vec<&str> = tools
        .iter()
        .filter(|t| excluded.contains(t.name) && !base_exposes(t))
        .map(|t| t.name)
        .collect();
    already_hidden.sort_unstable();
    if !already_hidden.is_empty() {
        // A no-op exclusion usually means the operator expected a different base, or typed
        // "-" for "_" inside a "+" name.
        let (verb, pronoun) = if already_hidden.len() == 1 {
            ("is", "it")
        } else {
            ("are", "them")
        };
        let hint = if mode.allowlist.is_empty() {
            ""
        } else {
            HYPHEN_HINT
        };
        return Err(ConfigError::ExposedTools(format!(
            "Invalid TELEGRAM_EXPOSED_TOOLS exclusion list: {} {verb} already hidden by {}; \
             remove {pronoun} from the '{EXCLUDE_SEPARATOR}' list.{hint}",
            already_hidden.join(", "),
            mode.base
        )));
    }

    let mut result = ExposedToolsResult::default();
    for tool in tools {
        if excluded.contains(tool.name) {
            result.excluded.push(tool.name.to_owned());
        } else if !base_exposes(tool) {
            result.hidden.push(tool.name.to_owned());
        }
    }
    Ok(result)
}

/// The runner's stderr line listing the tools the base mode hides, or `None` if none are.
#[must_use]
pub fn exposed_tools_hidden_notice(hidden: &[String]) -> Option<String> {
    if hidden.is_empty() {
        return None;
    }
    let mut sorted: Vec<&str> = hidden.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    Some(format!(
        "TELEGRAM_EXPOSED_TOOLS hides {} tool(s); list any of them after '+' to expose it: {}",
        hidden.len(),
        sorted.join(", ")
    ))
}

/// The runner's stderr line listing the tools the `-` list excludes, or `None` if none are.
#[must_use]
pub fn exposed_tools_excluded_notice(excluded: &[String]) -> Option<String> {
    if excluded.is_empty() {
        return None;
    }
    let mut sorted: Vec<&str> = excluded.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    Some(format!(
        "TELEGRAM_EXPOSED_TOOLS excludes {} tool(s) listed after '-': {}",
        excluded.len(),
        sorted.join(", ")
    ))
}

/// Default server-side ceiling for one tool call, just above the 50-second defaults of the
/// event-wait tools and below common one-minute client timeouts.
pub const TOOL_TIMEOUT_SECONDS_DEFAULT: f64 = 55.0;

/// `TELEGRAM_TOOL_TIMEOUT_SECONDS` in seconds. Unset, empty or unparsable gives 55; zero,
/// negative or NaN disables the timeout (`None`).
#[must_use]
pub fn tool_timeout_seconds(raw: Option<&str>) -> Option<f64> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Some(TOOL_TIMEOUT_SECONDS_DEFAULT);
    };
    match strconv::parse_float(raw) {
        Some(t) if t > 0.0 => Some(t),
        Some(_) => None,
        None => Some(TOOL_TIMEOUT_SECONDS_DEFAULT),
    }
}

/// The error text of a tool call that hit the timeout.
#[must_use]
pub fn tool_timeout_message(timeout_seconds: f64) -> String {
    format!(
        "Telegram MCP tool timed out after {}s (code: GEN-TIMEOUT). Completion is unknown; a \
         write may already have succeeded. Check destination state before retrying \
         non-idempotent operations.",
        strconv::format_g(timeout_seconds)
    )
}

#[cfg(test)]
mod tests {
    use super::super::golden;
    use super::*;

    fn registry(golden: &serde_json::Value) -> Vec<(String, bool)> {
        golden["registry"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t[0].as_str().unwrap().to_owned(), t[1].as_bool().unwrap()))
            .collect()
    }

    fn strings(v: &serde_json::Value) -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn exposed_tools_match_reference() {
        let g = golden::load();
        let reg = registry(&g);
        let tools: Vec<ToolExposure<'_>> = reg
            .iter()
            .map(|(name, read_only)| ToolExposure {
                name,
                read_only: *read_only,
            })
            .collect();
        for case in g["exposed_tools"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let parsed = parse_exposed_tools_mode(Some(input));
            if let Some(exit) = case["parsed"]["exit"].as_str() {
                assert_eq!(parsed.unwrap_err().to_string(), exit, "{input:?}");
                continue;
            }
            let mode = parsed.unwrap_or_else(|e| panic!("{input:?}: {e}"));
            assert_eq!(mode.base.as_str(), case["parsed"]["base"], "{input:?}");
            assert_eq!(mode.allowlist, strings(&case["parsed"]["allowlist"]));
            assert_eq!(mode.exclusions, strings(&case["parsed"]["exclusions"]));
            assert_eq!(mode.to_string(), case["parsed"]["str"]);
            let applied = apply_exposed_tools_mode(&mode, &tools);
            if let Some(exit) = case["applied"]["exit"].as_str() {
                assert_eq!(applied.unwrap_err().to_string(), exit, "{input:?}");
            } else {
                let applied = applied.unwrap();
                assert_eq!(
                    applied.hidden,
                    strings(&case["applied"]["hidden"]),
                    "{input:?}"
                );
                assert_eq!(applied.excluded, strings(&case["applied"]["excluded"]));
            }
        }
    }

    #[test]
    fn exposed_tools_default_is_all() {
        let mode = parse_exposed_tools_mode(None).unwrap();
        assert_eq!(mode, ExposedToolsMode::default());
        assert_eq!(mode.to_string(), "all");
        assert_eq!(ExposedToolsBase::None.to_string(), "none");
    }

    #[test]
    fn runner_notices() {
        assert_eq!(exposed_tools_hidden_notice(&[]), None);
        assert_eq!(exposed_tools_excluded_notice(&[]), None);
        let hidden = vec!["b_tool".to_owned(), "a_tool".to_owned()];
        assert_eq!(
            exposed_tools_hidden_notice(&hidden).unwrap(),
            "TELEGRAM_EXPOSED_TOOLS hides 2 tool(s); list any of them after '+' to expose it: \
             a_tool, b_tool"
        );
        assert_eq!(
            exposed_tools_excluded_notice(&hidden[..1]).unwrap(),
            "TELEGRAM_EXPOSED_TOOLS excludes 1 tool(s) listed after '-': b_tool"
        );
    }

    #[test]
    fn timeouts_match_reference() {
        let g = golden::load();
        for case in g["timeouts"].as_array().unwrap() {
            let input = case["input"].as_str();
            let got = tool_timeout_seconds(input).map(crate::strconv::float_repr);
            assert_eq!(got.as_deref(), case["tool"].as_str(), "{input:?}");
            if let (Some(t), Some(g)) = (tool_timeout_seconds(input), case["tool_g"].as_str()) {
                assert!(tool_timeout_message(t).contains(&format!("after {g}s ")));
            }
        }
    }

    #[test]
    fn timeout_message_text() {
        assert_eq!(
            tool_timeout_message(55.0),
            "Telegram MCP tool timed out after 55s (code: GEN-TIMEOUT). Completion is unknown; \
             a write may already have succeeded. Check destination state before retrying \
             non-idempotent operations."
        );
        assert!(tool_timeout_message(0.01).contains("after 0.01s"));
    }
}
