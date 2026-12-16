//! Per-tool file extension allowlists and size limits.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::ConfigError;
use super::paths::path_suffix_of;
use crate::strconv;

/// Built-in extension allowlists. Tools not listed (`send_file`, `upload_file`, ...) accept
/// any extension unless `TELEGRAM_FILE_EXTENSIONS` names them.
pub const DEFAULT_EXTENSION_ALLOWLISTS: &[(&str, &[&str])] = &[
    ("send_voice", &[".ogg", ".opus"]),
    ("send_sticker", &[".webp"]),
    ("set_profile_photo", &[".jpg", ".jpeg", ".png", ".webp"]),
    ("edit_chat_photo", &[".jpg", ".jpeg", ".png", ".webp"]),
    (
        "preview_custom_emoji",
        &[".webp", ".png", ".jpg", ".jpeg", ".tgs", ".webm"],
    ),
];

const MIB: u64 = 1024 * 1024;

/// Size limits for files a tool reads from disk.
pub const MAX_FILE_BYTES: &[(&str, u64)] = &[
    ("download_media", 200 * MIB),
    ("send_file", 200 * MIB),
    ("edit_message_media", 200 * MIB),
    ("upload_file", 200 * MIB),
    ("send_voice", 100 * MIB),
    ("send_sticker", 10 * MIB),
    ("set_profile_photo", 50 * MIB),
    ("edit_chat_photo", 50 * MIB),
    ("preview_custom_emoji", 20 * MIB),
    ("download_story_media", 200 * MIB),
    ("post_story", 200 * MIB),
    ("edit_story", 200 * MIB),
];

/// The size limit for a tool, if it has one.
#[must_use]
pub fn max_file_bytes(tool: &str) -> Option<u64> {
    MAX_FILE_BYTES
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|&(_, max)| max)
}

/// Parsed `TELEGRAM_FILE_EXTENSIONS`: tool name to its extension set.
pub type ExtensionOverrides = BTreeMap<String, BTreeSet<String>>;

/// The effective allowlists: defaults merged with `TELEGRAM_FILE_EXTENSIONS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionAllowlists {
    lists: BTreeMap<String, BTreeSet<String>>,
}

impl Default for ExtensionAllowlists {
    fn default() -> Self {
        let lists = DEFAULT_EXTENSION_ALLOWLISTS
            .iter()
            .map(|(tool, exts)| {
                (
                    (*tool).to_owned(),
                    exts.iter().map(|e| (*e).to_owned()).collect(),
                )
            })
            .collect();
        Self { lists }
    }
}

impl ExtensionAllowlists {
    /// The allowlist of a tool; `None` means any extension is accepted.
    #[must_use]
    pub fn get(&self, tool: &str) -> Option<&BTreeSet<String>> {
        self.lists.get(tool).filter(|set| !set.is_empty())
    }

    /// Compares the last suffix of `candidate`, lowercased, with the tool's allowlist.
    ///
    /// # Errors
    /// The refusal text when the extension is not allowed.
    pub fn check(&self, tool: &str, candidate: &Path) -> Result<(), String> {
        let Some(allowed) = self.get(tool) else {
            return Ok(());
        };
        let suffix = strconv::lower(&path_suffix_of(candidate));
        if allowed.contains(&suffix) {
            return Ok(());
        }
        let list: Vec<&str> = allowed.iter().map(String::as_str).collect();
        Err(format!(
            "File extension is not allowed for {tool}. Allowed: {}.",
            list.join(", ")
        ))
    }
}

fn token_is_valid(token: &str) -> bool {
    // ^\.[A-Za-z0-9_-]+$ on a token that is already stripped.
    token.strip_prefix('.').is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// Parses `tool:.ext,.ext;tool2:ext`. Tool names and extensions are lowercased and a missing
/// leading dot is added. Unset or blank gives no overrides.
///
/// # Errors
/// [`ConfigError::FileExtensions`] with the start-up message for a malformed entry, an
/// empty or malformed extension, or a tool named twice.
pub fn parse_file_extension_overrides(
    raw: Option<&str>,
) -> Result<ExtensionOverrides, ConfigError> {
    let raw = strconv::strip(raw.unwrap_or(""));
    let mut overrides = ExtensionOverrides::new();
    if raw.is_empty() {
        return Ok(overrides);
    }
    let invalid = format!("Invalid TELEGRAM_FILE_EXTENSIONS '{raw}'.");
    for entry in raw.split(';') {
        let entry = strconv::strip(entry);
        if entry.is_empty() {
            continue;
        }
        let (tool, raw_extensions) = match entry.split_once(':') {
            Some((tool, exts)) => (strconv::lower(strconv::strip(tool)), Some(exts)),
            None => (String::new(), None),
        };
        let Some(raw_extensions) = raw_extensions.filter(|_| !tool.is_empty()) else {
            return Err(ConfigError::FileExtensions(format!(
                "{invalid} Each entry must look like 'tool:.ext,.ext', entries separated by ';'."
            )));
        };
        let mut extensions = BTreeSet::new();
        for raw_extension in raw_extensions.split(',') {
            let stripped = strconv::strip(raw_extension);
            let mut token = strconv::lower(stripped);
            if token.is_empty() {
                return Err(ConfigError::FileExtensions(format!(
                    "{invalid} Tool '{tool}' has an empty extension entry."
                )));
            }
            if !token.starts_with('.') {
                token.insert(0, '.');
            }
            if !token_is_valid(&token) {
                return Err(ConfigError::FileExtensions(format!(
                    "{invalid} Malformed extension '{stripped}' for tool '{tool}'."
                )));
            }
            extensions.insert(token);
        }
        if overrides.contains_key(&tool) {
            // Last-wins would silently hand the operator a different allowlist than written.
            return Err(ConfigError::FileExtensions(format!(
                "{invalid} Tool '{tool}' is named more than once."
            )));
        }
        overrides.insert(tool, extensions);
    }
    Ok(overrides)
}

/// Defaults plus overrides, where a named tool's set replaces its default. Validate against
/// the full registry, before exposure pruning, so that narrowing a hidden tool's extensions
/// is still accepted.
///
/// # Errors
/// [`ConfigError::FileExtensions`] when an override names a tool that is not registered.
pub fn apply_file_extension_overrides(
    overrides: ExtensionOverrides,
    registered_tools: &[&str],
) -> Result<ExtensionAllowlists, ConfigError> {
    let unknown: Vec<&str> = overrides
        .keys()
        .map(String::as_str)
        .filter(|tool| !registered_tools.contains(tool))
        .collect();
    if !unknown.is_empty() {
        return Err(ConfigError::FileExtensions(format!(
            "Invalid TELEGRAM_FILE_EXTENSIONS: unknown tool(s) {}.",
            unknown.join(", ")
        )));
    }
    let mut lists = ExtensionAllowlists::default();
    lists.lists.extend(overrides);
    Ok(lists)
}

#[cfg(test)]
mod tests {
    use super::super::golden;
    use super::*;

    #[test]
    fn overrides_match_reference() {
        let g = golden::load();
        for case in g["file_extensions"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let got = parse_file_extension_overrides(Some(input));
            if let Some(exit) = case["exit"].as_str() {
                assert_eq!(got.unwrap_err().to_string(), exit, "{input:?}");
            } else {
                let got = got.unwrap();
                let want: ExtensionOverrides = serde_json::from_value(case["ok"].clone()).unwrap();
                assert_eq!(got, want, "{input:?}");
            }
        }
        assert!(parse_file_extension_overrides(None).unwrap().is_empty());
    }

    #[test]
    fn apply_replaces_defaults_and_rejects_unknown_tools() {
        let overrides =
            parse_file_extension_overrides(Some("send_voice:mp3;send_file:pdf")).unwrap();
        let lists = apply_file_extension_overrides(overrides.clone(), &["send_voice", "send_file"])
            .unwrap();
        assert_eq!(
            lists.get("send_voice").unwrap().iter().collect::<Vec<_>>(),
            [".mp3"]
        );
        assert!(lists.get("send_sticker").is_some());
        assert!(lists.get("upload_file").is_none());
        assert_eq!(
            apply_file_extension_overrides(overrides, &["send_voice"])
                .unwrap_err()
                .to_string(),
            "Invalid TELEGRAM_FILE_EXTENSIONS: unknown tool(s) send_file."
        );
    }

    #[test]
    fn check_uses_last_lowercased_suffix() {
        let lists = ExtensionAllowlists::default();
        assert!(lists.check("send_sticker", Path::new("/r/a.WEBP")).is_ok());
        assert!(lists.check("send_file", Path::new("/r/a.exe")).is_ok());
        assert_eq!(
            lists
                .check("send_sticker", Path::new("/r/a.txt"))
                .unwrap_err(),
            "File extension is not allowed for send_sticker. Allowed: .webp."
        );
        assert_eq!(
            lists
                .check("edit_chat_photo", Path::new("/r/a.png.txt"))
                .unwrap_err(),
            "File extension is not allowed for edit_chat_photo. Allowed: .jpeg, .jpg, .png, .webp."
        );
        assert!(lists.check("send_voice", Path::new("/r/.ogg")).is_err());
    }

    #[test]
    fn size_limits() {
        assert_eq!(max_file_bytes("send_sticker"), Some(10 * 1024 * 1024));
        assert_eq!(max_file_bytes("get_history"), None);
        assert_eq!(
            max_file_bytes("download_story_media"),
            max_file_bytes("download_media")
        );
        assert_eq!(max_file_bytes("post_story"), max_file_bytes("send_file"));
    }
}
