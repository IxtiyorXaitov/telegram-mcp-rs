//! Editing an MCP client's JSON configuration file without disturbing the rest of it.
//!
//! The files are JSON with comments and trailing commas (VS Code writes them that way). They
//! are edited as text: only the server entry changes, and every comment, blank line and
//! indent the user wrote stays where it was. A file is replaced through a temporary file in
//! the same folder, so an app never reads half of it, and the first version the page touched is
//! kept next to it as `<file>.bak`.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstNode, CstObject, CstRootNode};

/// Who an existing server entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    /// It starts `telegram-mcp`.
    Ours,
    /// Another program was configured under the same name.
    Other,
}

/// What the files may contain: comments and trailing commas, nothing looser.
fn options() -> ParseOptions {
    ParseOptions {
        allow_comments: true,
        allow_loose_object_property_names: false,
        allow_trailing_commas: true,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    }
}

fn parse(text: &str, path: &Path) -> Result<CstRootNode, String> {
    let text = if text.trim().is_empty() { "{}\n" } else { text };
    CstRootNode::parse(text, &options())
        .map_err(|e| format!("{} is not valid JSON ({e}); fix it first", path.display()))
}

fn root_object(root: &CstRootNode, path: &Path) -> Result<CstObject, String> {
    root.object_value_or_create()
        .ok_or_else(|| format!("{} does not hold a JSON object", path.display()))
}

/// Whether `command` names the `telegram-mcp` program, on any system.
pub(crate) fn is_our_command(command: &str) -> bool {
    let name = command
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    let name = name
        .len()
        .checked_sub(4)
        .and_then(|cut| {
            name.get(cut..)
                .filter(|ext| ext.eq_ignore_ascii_case(".exe"))
                .and_then(|_| name.get(..cut))
        })
        .unwrap_or(name);
    name.eq_ignore_ascii_case("telegram-mcp")
}

fn string_of(node: Option<CstNode>) -> Option<String> {
    node?.as_string_lit()?.decoded_value().ok()
}

/// The owner of the entry `name` under `key` in the file text, `None` when there is none.
pub(crate) fn entry_owner(
    text: &str,
    path: &Path,
    key: &str,
    name: &str,
) -> Result<Option<Owner>, String> {
    let root = parse(text, path)?;
    let Some(prop) = root
        .object_value()
        .and_then(|o| o.object_value(key))
        .and_then(|servers| servers.get(name))
    else {
        return Ok(None);
    };
    let command = prop
        .object_value()
        .and_then(|entry| string_of(entry.get("command").and_then(|c| c.value())));
    Ok(Some(if command.as_deref().is_some_and(is_our_command) {
        Owner::Ours
    } else {
        Owner::Other
    }))
}

/// The file text with the entry `name` under `key` set to `entry`, or removed for `None`.
pub(crate) fn with_entry(
    text: &str,
    path: &Path,
    key: &str,
    name: &str,
    entry: Option<CstInputValue>,
) -> Result<String, String> {
    let root = parse(text, path)?;
    let object = root_object(&root, path)?;
    let not_object = || format!("\"{key}\" in {} is not an object", path.display());
    match entry {
        Some(value) => {
            // A file written on one line gets lines, so the new entry is indented sensibly.
            object.ensure_multiline();
            let servers = object.object_value_or_create(key).ok_or_else(not_object)?;
            match servers.get(name) {
                Some(prop) => prop.set_value(value),
                None => {
                    servers.append(name, value);
                }
            }
        }
        None => {
            if object.get(key).is_some() {
                let servers = object.object_value(key).ok_or_else(not_object)?;
                if let Some(prop) = servers.get(name) {
                    prop.remove();
                }
            }
        }
    }
    let mut out = root.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// Reads a configuration file; `None` when it does not exist.
pub(crate) fn read(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read: {e}", path.display())),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The backup of `path`: the file as it was before the page first changed it.
pub(crate) fn backup_path(path: &Path) -> PathBuf {
    with_suffix(path, ".bak")
}

/// Replaces the file at `path` with `text`. A link is followed, so the file it points to is
/// changed and the link stays. Before the first change the file is copied to `<file>.bak`; an
/// existing backup is kept. The new file keeps the old one's permissions.
pub(crate) fn write(path: &Path, text: &str) -> Result<(), String> {
    let target = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path)
            .map_err(|e| format!("{} cannot be followed: {e}", path.display()))?,
        _ => path.to_path_buf(),
    };
    let before = match fs::metadata(&target) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{} cannot be read: {e}", target.display())),
    };
    if let Some(m) = &before {
        if m.permissions().readonly() {
            return Err(format!(
                "{} is read-only, so it was left as it is",
                target.display()
            ));
        }
        let backup = backup_path(&target);
        if !backup.exists() {
            fs::copy(&target, &backup)
                .map_err(|e| format!("No backup of {} could be made: {e}", target.display()))?;
        }
    }
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if before.is_none() {
        fs::create_dir_all(dir).map_err(|e| format!("{} cannot be created: {e}", dir.display()))?;
    }
    let name = target
        .file_name()
        .map_or_else(|| "config".into(), |n| n.to_string_lossy());
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        if let Some(m) = &before {
            fs::set_permissions(&tmp, m.permissions())?;
        }
        fs::rename(&tmp, &target)
    })();
    written.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{} cannot be written: {e}", target.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VSCODE: &str = r#"{
	// Servers I use at work.
	"servers": {
		"github": {
			"type": "http",
			"url": "https://example.com/mcp", // remote
		},
	},
	/* keep */ "inputs": [],
}
"#;

    fn entry(command: &str) -> CstInputValue {
        CstInputValue::Object(vec![
            ("type".to_owned(), "stdio".into()),
            ("command".to_owned(), command.into()),
        ])
    }

    #[test]
    fn comments_and_trailing_commas_survive_an_edit() {
        let path = Path::new("mcp.json");
        assert_eq!(entry_owner(VSCODE, path, "servers", "telegram"), Ok(None));
        let added = with_entry(
            VSCODE,
            path,
            "servers",
            "telegram",
            Some(entry("/bin/telegram-mcp")),
        )
        .unwrap();
        for kept in [
            "// Servers I use at work.",
            "// remote",
            "/* keep */",
            "\"github\"",
        ] {
            assert!(added.contains(kept), "{kept} lost in {added}");
        }
        assert!(added.contains("\t\t\"telegram\": {\n\t\t\t\"type\": \"stdio\","));
        assert_eq!(
            entry_owner(&added, path, "servers", "telegram"),
            Ok(Some(Owner::Ours))
        );
        // Replacing changes only the entry; removing gives the file back as it was.
        let replaced = with_entry(
            &added,
            path,
            "servers",
            "telegram",
            Some(entry("/opt/telegram-mcp")),
        )
        .unwrap();
        assert!(replaced.contains("/opt/telegram-mcp") && !replaced.contains("/bin/telegram"));
        let removed = with_entry(&replaced, path, "servers", "telegram", None).unwrap();
        assert_eq!(removed, VSCODE);
    }

    #[test]
    fn empty_and_missing_parts_are_created() {
        let path = Path::new("c.json");
        let text = with_entry("", path, "mcpServers", "telegram", Some(entry("x"))).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"mcpServers": {"telegram": {"type": "stdio", "command": "x"}}})
        );
        let text = with_entry(
            "{\"mcpServers\": {}}",
            path,
            "mcpServers",
            "telegram",
            Some(entry("x")),
        )
        .unwrap();
        assert_eq!(
            text,
            "{\n  \"mcpServers\": {\n    \"telegram\": {\n      \"type\": \"stdio\",\n      \"command\": \"x\"\n    }\n  }\n}\n"
        );
        // Removing from a file without the entry changes nothing.
        let text = "{\"a\": 1}\n";
        assert_eq!(
            with_entry(text, path, "mcpServers", "telegram", None).unwrap(),
            text
        );
    }

    #[test]
    fn files_that_cannot_be_edited_are_refused() {
        let path = Path::new("c.json");
        for text in ["{broken", "[1]", "{'a': 1}", "{\"mcpServers\": 5}"] {
            assert!(
                with_entry(text, path, "mcpServers", "telegram", Some(entry("x"))).is_err(),
                "{text}"
            );
        }
        assert!(with_entry("{\"mcpServers\": 5}", path, "mcpServers", "telegram", None).is_err());
    }

    #[test]
    fn our_entries_are_told_apart() {
        for ours in [
            "/home/a/.local/bin/telegram-mcp",
            "C:\\Programs\\telegram-mcp\\telegram-mcp.exe",
            "TELEGRAM-MCP.EXE",
            "telegram-mcp",
        ] {
            assert!(is_our_command(ours), "{ours}");
        }
        for other in ["npx", "/bin/telegram-mcp-login", "uvx telegram", "exe", ""] {
            assert!(!is_our_command(other), "{other}");
        }
        let text = r#"{"mcpServers": {"telegram": {"command": "npx", "args": ["x"]}}}"#;
        assert_eq!(
            entry_owner(text, Path::new("c"), "mcpServers", "telegram"),
            Ok(Some(Owner::Other))
        );
    }

    #[test]
    fn writing_keeps_the_first_backup_and_the_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.json");
        write(&path, "{}\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
        assert!(!backup_path(&path).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        write(&path, "{\"a\": 1}\n").unwrap();
        write(&path, "{\"a\": 2}\n").unwrap();
        assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), "{}\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\": 2}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }
        // No temporary file is left behind.
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_changed_where_it_lives() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-config.json");
        fs::write(&real, "{}\n").unwrap();
        let link = dir.path().join("config.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write(&link, "{\"a\": 1}\n").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "{\"a\": 1}\n");
        assert!(backup_path(&real).exists());
    }

    #[cfg(unix)]
    #[test]
    fn read_only_files_are_left_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "{}\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(write(&path, "{\"a\": 1}\n").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
    }
}
