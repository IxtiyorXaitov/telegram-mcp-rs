//! Path checks and resolution for file-path tools.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

use super::extensions::{ExtensionAllowlists, max_file_bytes};
use super::roots::{DEFAULT_DOWNLOAD_SUBDIR, EffectiveRoots, ensure_allowed_roots};
use crate::strconv;

/// Characters that are refused anywhere in a raw path: shell wildcards, `~` and NUL. On
/// Windows `~` is refused only at the start of a path (see [`forbidden_path_pattern_error`]).
pub const DISALLOWED_PATH_PATTERNS: &[char] = &['*', '?', '[', ']', '{', '}', '~', '\0'];

fn is_separator_on(c: char, windows: bool) -> bool {
    c == '/' || (windows && c == '\\')
}

/// Path separators on this platform: `/`, plus `\` on Windows.
pub(crate) fn is_separator(c: char) -> bool {
    is_separator_on(c, cfg!(windows))
}

/// The refusal for an empty path, a wildcard or shell pattern, or a `..` component; `None`
/// when the raw path is acceptable.
///
/// On Windows `\` separates components too, so `a\..\b` is a traversal there, and so is a
/// component like `.. ` that Windows reads as `..` once it drops trailing dots and spaces.
/// `~` is refused there only at the start of the path: inside a component it is part of a
/// short name such as `C:\PROGRA~1`, which means nothing to a shell.
#[must_use]
pub fn forbidden_path_pattern_error(raw_path: &str) -> Option<&'static str> {
    pattern_error(raw_path, cfg!(windows))
}

fn pattern_error(raw_path: &str, windows: bool) -> Option<&'static str> {
    let value = strconv::strip(raw_path);
    if value.is_empty() {
        return Some("Path must not be empty.");
    }
    let wildcard = if windows {
        value.starts_with('~')
            || value.contains(|c: char| c != '~' && DISALLOWED_PATH_PATTERNS.contains(&c))
    } else {
        value.contains(DISALLOWED_PATH_PATTERNS)
    };
    if wildcard {
        return Some("Path contains disallowed wildcard/shell patterns.");
    }
    let traversal = |part: &str| {
        part == ".."
            || (windows && part.starts_with("..") && part.chars().all(|c| c == '.' || c == ' '))
    };
    if value.split(|c| is_separator_on(c, windows)).any(traversal) {
        return Some("Path traversal is not allowed.");
    }
    None
}

/// [`fs::canonicalize`], but on Windows without the `\\?\` prefix the system puts in front of
/// the result, whenever the plain spelling names the same file. Roots and candidate paths both
/// go through it, so a containment check compares like with like, and the paths shown to the
/// user read `C:\Users\...`.
///
/// # Errors
/// The error of [`fs::canonicalize`]: the path does not exist or cannot be resolved.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(plain_path)
}

#[cfg(windows)]
fn plain_path(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(plain_verbatim) {
        Some(plain) => PathBuf::from(plain),
        None => path,
    }
}

#[cfg(not(windows))]
fn plain_path(path: PathBuf) -> PathBuf {
    path
}

/// Splits a Windows verbatim path into the prefix of its plain spelling and the rest:
/// `\\?\C:\x` gives `("C:", "\x")`, `\\?\UNC\srv\share\x` gives `("\\", "srv\share\x")`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn split_verbatim(path: &str) -> Option<(String, &str)> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return Some((r"\\".to_owned(), rest));
    }
    let rest = path.strip_prefix(r"\\?\")?;
    let mut chars = rest.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    if chars.next() != Some(':') || !chars.as_str().starts_with('\\') {
        return None;
    }
    Some((format!("{}:", drive.to_ascii_uppercase()), chars.as_str()))
}

/// Whether Win32 path handling keeps `name` as it is: it is not `.` or `..`, a reserved device
/// name (`CON`, `nul.txt`, `COM1`), it does not end in a dot or a space and has no character
/// that is invalid outside a verbatim path.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn plain_safe_name(name: &str) -> bool {
    const RESERVED: &[&str] = &["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if name.is_empty() || name.ends_with(['.', ' ']) {
        return false;
    }
    if name
        .chars()
        .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_uppercase();
    let numbered = ["COM", "LPT"].iter().any(|dev| {
        upper.strip_prefix(dev).is_some_and(|n| {
            let mut digits = n.chars();
            matches!(
                (digits.next(), digits.next()),
                (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        })
    });
    !numbered && !RESERVED.contains(&upper.as_str())
}

/// The plain spelling of a verbatim path (`\\?\C:\x` becomes `C:\x`, `\\?\UNC\srv\share\x`
/// becomes `\\srv\share\x`) when it means the same thing; `None` otherwise.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn plain_verbatim(path: &str) -> Option<String> {
    let (prefix, rest) = split_verbatim(path)?;
    let names: Vec<&str> = rest.split('\\').filter(|n| !n.is_empty()).collect();
    // A UNC path needs a server and a share.
    let unc = prefix.starts_with('\\');
    if (unc && names.len() < 2) || !names.iter().all(|n| plain_safe_name(n)) {
        return None;
    }
    Some(format!("{prefix}{rest}"))
}

/// The final name of a path string: the last non-empty, non-`.` component, or `""`.
#[must_use]
pub fn path_name(path: &str) -> &str {
    path.split(is_separator)
        .rev()
        .find(|part| !part.is_empty() && *part != ".")
        .unwrap_or("")
}

/// The suffix of a final component: the text from the last dot, unless the dot is the first
/// or the last character (`.bashrc` and `a.` have no suffix).
#[must_use]
pub fn path_suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => name.get(i..).unwrap_or(""),
        _ => "",
    }
}

/// `path` with ` (n)` added before its suffix: `photo.jpg` becomes `photo (2).jpg`, `notes`
/// becomes `notes (2)`. Used to pick a free name instead of replacing a file.
#[must_use]
pub fn numbered_path(path: &Path, n: u32) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let suffix = path_suffix(&name);
    let stem = name.get(..name.len() - suffix.len()).unwrap_or(&name);
    path.with_file_name(format!("{stem} ({n}){suffix}"))
}

/// [`path_suffix`] of a resolved path.
pub(crate) fn path_suffix_of(path: &Path) -> String {
    match path.components().next_back() {
        Some(Component::Normal(name)) => path_suffix(&name.to_string_lossy()).to_owned(),
        _ => String::new(),
    }
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    }
}

/// Non-strict resolution: makes the path absolute, then follows symlinks component by
/// component as far as the path exists; from the first missing component on, the rest is
/// joined lexically, with `..` removing the previous component.
#[must_use]
pub fn resolve_lenient(path: &Path) -> PathBuf {
    const MAX_LINKS: usize = 40;
    let path = absolute(path);
    let mut resolved = PathBuf::new();
    let mut queue: VecDeque<OsString> = VecDeque::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => resolved.push(comp.as_os_str()),
            other => queue.push_back(other.as_os_str().to_os_string()),
        }
    }
    let mut links = 0usize;
    while let Some(name) = queue.pop_front() {
        if name == "." || name.is_empty() {
            continue;
        }
        if name == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&name);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                links += 1;
                let target = match fs::read_link(&next) {
                    Ok(target) if links <= MAX_LINKS => target,
                    // A loop or an unreadable link stays unresolved, with the rest appended
                    // as written.
                    _ => {
                        let mut out = next;
                        out.extend(queue);
                        return out;
                    }
                };
                let mut front: Vec<OsString> = Vec::new();
                for comp in target.components() {
                    match comp {
                        Component::Prefix(_) | Component::RootDir => {
                            resolved = PathBuf::new();
                            resolved.push(comp.as_os_str());
                            front.clear();
                        }
                        other => front.push(other.as_os_str().to_os_string()),
                    }
                }
                for item in front.into_iter().rev() {
                    queue.push_front(item);
                }
            }
            _ => resolved = next,
        }
    }
    with_canonical_existing_part(resolved)
}

/// `path` with its longest existing leading part replaced by its [`canonicalize`]d form and the
/// rest appended unchanged. Symlinks are already resolved at this point; this brings the
/// spelling in line with the roots, which matters on Windows, where `C:\PROGRA~1` and a
/// different letter case name the same folder as `C:\Program Files`.
fn with_canonical_existing_part(path: PathBuf) -> PathBuf {
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let mut head = path.as_path();
    loop {
        if let Ok(mut real) = canonicalize(head) {
            real.extend(missing.iter().rev());
            return real;
        }
        match (head.parent(), head.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                head = parent;
            }
            _ => return path,
        }
    }
}

fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn is_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// Windows path prefixes compared by what they name: `C:` and `\\?\C:` (any letter case) are one
/// drive, `\\srv\share` and `\\?\UNC\srv\share` one share.
fn same_component(a: Component<'_>, b: Component<'_>) -> bool {
    match (a, b) {
        (Component::Prefix(a), Component::Prefix(b)) => match (a.kind(), b.kind()) {
            (
                Prefix::Disk(x) | Prefix::VerbatimDisk(x),
                Prefix::Disk(y) | Prefix::VerbatimDisk(y),
            ) => x.eq_ignore_ascii_case(&y),
            (
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share),
                Prefix::UNC(server2, share2) | Prefix::VerbatimUNC(server2, share2),
            ) => server == server2 && share == share2,
            _ => a == b,
        },
        _ => a == b,
    }
}

/// [`Path::starts_with`] with [`same_component`]; `exact` also needs the lengths to match.
fn has_root_prefix(candidate: &Path, root: &Path, exact: bool) -> bool {
    let mut parts = candidate.components();
    for want in root.components() {
        match parts.next() {
            Some(part) if same_component(part, want) => {}
            _ => return false,
        }
    }
    !exact || parts.next().is_none()
}

/// A file root matches only itself; a directory root matches itself and everything below it
/// (compared by whole components).
#[must_use]
pub fn path_is_within_root(candidate: &Path, root: &Path) -> bool {
    let root = resolve_lenient(root);
    has_root_prefix(candidate, &root, is_file(&root))
}

/// [`path_is_within_root`] for any of `roots`.
#[must_use]
pub fn path_is_within_any_root(candidate: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| path_is_within_root(candidate, root))
}

/// The directory relative paths are joined to: the first root, or its parent when the first
/// root is not a directory.
#[must_use]
pub fn first_resolution_root(roots: &[PathBuf]) -> Option<PathBuf> {
    let first = roots.first()?;
    if is_dir(first) {
        Some(first.clone())
    } else {
        Some(
            first
                .parent()
                .map_or_else(|| first.clone(), Path::to_path_buf),
        )
    }
}

fn join_to_first_root(roots: &[PathBuf], raw: &str) -> PathBuf {
    let candidate = PathBuf::from(raw);
    if candidate.is_absolute() {
        return candidate;
    }
    match first_resolution_root(roots) {
        Some(root) => root.join(candidate),
        None => candidate,
    }
}

fn size_error(tool: &str, candidate: &Path, raw: &str) -> Result<(), String> {
    let Some(max) = max_file_bytes(tool) else {
        return Ok(());
    };
    let size = fs::metadata(candidate)
        .map_err(|_| format!("File not found: {raw}"))?
        .len();
    if size > max {
        return Err(format!(
            "File is too large for {tool}: {size} bytes (limit: {max} bytes)."
        ));
    }
    Ok(())
}

/// The resolved path of a file a tool may read.
///
/// Order of checks: allowed roots, path patterns, strict resolution (symlinks resolved before
/// the containment check), containment, regular file, readable, extension, size.
///
/// Every resolution failure (a missing file, `a.txt/x`, a symlink loop, a permission error)
/// is reported as `File not found: <raw>`.
///
/// # Errors
/// The user-facing refusal text.
pub fn resolve_readable_file_path(
    raw_path: &str,
    roots: &EffectiveRoots,
    tool: &str,
    allowlists: &ExtensionAllowlists,
) -> Result<PathBuf, String> {
    let roots = ensure_allowed_roots(roots, tool)?;
    if let Some(error) = forbidden_path_pattern_error(raw_path) {
        return Err(error.to_owned());
    }
    let candidate = join_to_first_root(roots, strconv::strip(raw_path));
    let candidate = canonicalize(&candidate).map_err(|_| format!("File not found: {raw_path}"))?;
    if !path_is_within_any_root(&candidate, roots) {
        return Err("Path is outside allowed roots.".to_owned());
    }
    if !is_file(&candidate) {
        return Err(format!("Path is not a file: {}", candidate.display()));
    }
    if fs::File::open(&candidate).is_err() {
        return Err(format!("File is not readable: {}", candidate.display()));
    }
    allowlists.check(tool, &candidate)?;
    size_error(tool, &candidate, raw_path)?;
    Ok(candidate)
}

/// Whether the process can create files in `dir`.
///
/// This checks the permission bits only: a directory with no write bit at all is refused,
/// while one writable by another user only is accepted here and fails later at the actual
/// write.
fn dir_is_writable(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|m| m.is_dir() && !m.permissions().readonly())
}

/// Where a tool may write a file.
///
/// An explicit `raw_path` is pattern-checked and joined to the first root when relative.
/// Without one the file goes to `<first root>/<download subdir>/<basename of
/// default_filename>`; the subdir (`TELEGRAM_DOWNLOAD_SUBDIR`, default `downloads`) is skipped
/// when it is empty or `.`, or when the root is already named like it. Both the candidate and
/// its parent must lie within the roots, the extension must be allowed, and the parent is
/// created (even if the writability check then refuses it) before it is checked.
///
/// A failing `mkdir` (for example a parent path that is an existing file) is reported as
/// `Directory not writable: <parent>`.
///
/// # Errors
/// The user-facing refusal text.
pub fn resolve_writable_file_path(
    raw_path: Option<&str>,
    default_filename: &str,
    roots: &EffectiveRoots,
    tool: &str,
    allowlists: &ExtensionAllowlists,
    download_subdir: Option<&str>,
) -> Result<PathBuf, String> {
    let roots = ensure_allowed_roots(roots, tool)?;
    let candidate = if let Some(raw) = raw_path.filter(|raw| !strconv::strip(raw).is_empty()) {
        if let Some(error) = forbidden_path_pattern_error(raw) {
            return Err(error.to_owned());
        }
        join_to_first_root(roots, strconv::strip(raw))
    } else {
        let safe_name = path_name(default_filename);
        let first_root = first_resolution_root(roots).unwrap_or_default();
        let subdir = strconv::strip(download_subdir.unwrap_or(DEFAULT_DOWNLOAD_SUBDIR));
        if !subdir.is_empty() && subdir != "." {
            let root_name = first_root
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            if strconv::lower(&root_name) == strconv::lower(subdir) {
                first_root.join(safe_name)
            } else {
                first_root.join(subdir).join(safe_name)
            }
        } else {
            first_root.join(safe_name)
        }
    };
    let candidate = resolve_lenient(&candidate);
    let parent = resolve_lenient(candidate.parent().unwrap_or(&candidate));
    if !path_is_within_any_root(&candidate, roots) || !path_is_within_any_root(&parent, roots) {
        return Err("Path is outside allowed roots.".to_owned());
    }
    allowlists.check(tool, &candidate)?;
    let not_writable = || format!("Directory not writable: {}", parent.display());
    fs::create_dir_all(&parent).map_err(|_| not_writable())?;
    if !dir_is_writable(&parent) {
        return Err(not_writable());
    }
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::super::golden;
    use super::super::roots::RootsStatus;
    use super::*;

    fn ready(roots: Vec<PathBuf>) -> EffectiveRoots {
        EffectiveRoots {
            roots,
            status: RootsStatus::Ready,
        }
    }

    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = canonicalize(tmp.path()).unwrap();
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        (tmp, root, outside)
    }

    #[test]
    fn numbered_paths() {
        let dir = Path::new("dir");
        assert_eq!(
            numbered_path(&dir.join("photo.jpg"), 1),
            dir.join("photo (1).jpg")
        );
        assert_eq!(numbered_path(&dir.join("notes"), 2), dir.join("notes (2)"));
        assert_eq!(
            numbered_path(&dir.join(".bashrc"), 1),
            dir.join(".bashrc (1)")
        );
        assert_eq!(
            numbered_path(&dir.join("a.tar.gz"), 3),
            dir.join("a.tar (3).gz")
        );
    }

    #[test]
    fn patterns_match_reference() {
        // The reference table is for `/`-separated paths.
        let g = golden::load();
        for case in g["path_patterns"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            assert_eq!(
                pattern_error(input, false),
                case["error"].as_str(),
                "{input:?}"
            );
        }
        #[cfg(not(windows))]
        assert_eq!(forbidden_path_pattern_error("a\\..\\b"), None);
    }

    #[test]
    fn windows_patterns() {
        let wildcard = Some("Path contains disallowed wildcard/shell patterns.");
        let traversal = Some("Path traversal is not allowed.");
        for (input, want) in [
            (r"C:\Users\RUNNER~1\AppData\x.txt", None),
            (r"C:\PROGRA~1\a~b", None),
            ("~", wildcard),
            (r"~\x", wildcard),
            ("~/x", wildcard),
            (" ~user", wildcard),
            (r"\\?\C:\x", wildcard),
            ("a*b", wildcard),
            (r"a\..\b", traversal),
            (r"..\x", traversal),
            (r"C:\root\..", traversal),
            (r"a\.. \b", traversal),
            (r"a\....", traversal),
            ("a/../b", traversal),
            (r"a\..b", None),
            (r"a\.\b", None),
            (r"\\server\share\x", None),
        ] {
            assert_eq!(pattern_error(input, true), want, "{input:?}");
        }
        assert_eq!(
            forbidden_path_pattern_error(r"a\..\b").is_some(),
            cfg!(windows)
        );
    }

    #[test]
    fn verbatim_paths_lose_their_prefix_only_when_it_is_safe() {
        for (input, want) in [
            (r"\\?\C:\Users\me\file.txt", Some(r"C:\Users\me\file.txt")),
            (r"\\?\c:\", Some(r"C:\")),
            (r"\\?\UNC\srv\share\dir", Some(r"\\srv\share\dir")),
            (r"\\?\UNC\srv\share", Some(r"\\srv\share")),
            (r"\\?\UNC\srv", None),
            (r"\\?\C:\dir\nul", None),
            (r"\\?\C:\dir\Com1.txt", None),
            ("\\\\?\\C:\\dir\\lpt\u{b9}", None),
            (r"\\?\C:\dir\aux .log", None),
            (r"\\?\C:\dir\trailing.", None),
            (r"\\?\C:\dir\trailing ", None),
            (r"\\?\C:\dir\a:b", None),
            (r"\\?\C:\dir\a/b", None),
            (r"\\?\C:\dir\..\x", None),
            (r"\\?\C:", None),
            (r"\\?\Volume{0}\x", None),
            (r"\\.\C:\x", None),
            (r"C:\plain", None),
            (
                r"\\?\C:\dir\com10\console\nul_x\connect",
                Some(r"C:\dir\com10\console\nul_x\connect"),
            ),
        ] {
            assert_eq!(plain_verbatim(input).as_deref(), want, "{input:?}");
        }
    }

    /// A root and a path spelled differently but naming the same folder: through a symlinked
    /// temp folder on macOS, an 8.3 short name on Windows runners, plainly on Linux.
    #[test]
    fn other_spellings_of_a_root_still_match() {
        let tmp = tempfile::tempdir().unwrap();
        let raw_root = tmp.path().join("root");
        fs::create_dir(&raw_root).unwrap();
        let root = canonicalize(&raw_root).unwrap();
        fs::write(root.join("doc.txt"), "ok").unwrap();
        let roots = ready(vec![root.clone()]);
        let lists = ExtensionAllowlists::default();
        let raw = |name: &str| raw_root.join(name).to_string_lossy().into_owned();
        assert_eq!(
            resolve_readable_file_path(&raw("doc.txt"), &roots, "send_file", &lists),
            Ok(root.join("doc.txt"))
        );
        assert_eq!(
            resolve_writable_file_path(
                Some(&raw("new/out.bin")),
                "x",
                &roots,
                "download_media",
                &lists,
                None
            ),
            Ok(root.join("new").join("out.bin"))
        );
        assert_eq!(
            resolve_lenient(&raw_root.join("a/b")),
            root.join("a").join("b")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_letter_case_and_separators_do_not_matter() {
        let (_tmp, root, outside) = layout();
        fs::write(root.join("doc.txt"), "ok").unwrap();
        let roots = ready(vec![root.clone()]);
        let lists = ExtensionAllowlists::default();
        let upper = root.to_str().unwrap().to_uppercase();
        let slashed = root.to_str().unwrap().replace('\\', "/");
        for base in [&upper, &slashed] {
            assert_eq!(
                resolve_readable_file_path(
                    &format!(r"{base}\DOC.TXT"),
                    &roots,
                    "send_file",
                    &lists
                ),
                Ok(root.join("doc.txt"))
            );
            assert_eq!(
                resolve_writable_file_path(
                    Some(&format!("{base}/sub/new.bin")),
                    "x",
                    &roots,
                    "download_media",
                    &lists,
                    None
                ),
                Ok(root.join("sub").join("new.bin"))
            );
        }
        // A verbatim root still contains plain candidates, and the other way round.
        let verbatim = PathBuf::from(format!(r"\\?\{}", root.display()));
        assert!(path_is_within_root(&root.join("x"), &verbatim));
        assert!(path_is_within_root(&verbatim.join("x"), &root));
        assert!(!path_is_within_root(&outside.join("x"), &verbatim));
        // Traversal and escapes are still refused.
        for raw in [r"sub\..\..\outside\x.bin", r"..\outside\x.bin"] {
            assert_eq!(
                resolve_writable_file_path(Some(raw), "x", &roots, "download_media", &lists, None)
                    .unwrap_err(),
                "Path traversal is not allowed."
            );
        }
        let elsewhere = outside.join("x.bin");
        for raw in [
            elsewhere.to_str().unwrap().to_owned(),
            elsewhere.to_str().unwrap().to_lowercase(),
            r"\outside.bin".to_owned(),
            r"C:outside.bin".to_owned(),
        ] {
            assert_eq!(
                resolve_writable_file_path(Some(&raw), "x", &roots, "download_media", &lists, None)
                    .unwrap_err(),
                "Path is outside allowed roots.",
                "{raw}"
            );
        }
        assert!(!outside.join("x.bin").exists());
    }

    #[test]
    fn suffix_matches_reference() {
        let g = golden::load();
        for case in g["suffixes"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            assert_eq!(
                path_suffix(path_name(input)),
                case["suffix"].as_str().unwrap(),
                "{input:?}"
            );
        }
        assert_eq!(path_suffix_of(Path::new("/a/b.TXT")), ".TXT");
        assert_eq!(path_suffix_of(Path::new("/")), "");
    }

    #[test]
    fn readable_relative_path_resolves_inside_first_root() {
        let (_tmp, root, _) = layout();
        let target = root.join("document.txt");
        fs::write(&target, "ok").unwrap();
        let got = resolve_readable_file_path(
            "document.txt",
            &ready(vec![root]),
            "send_file",
            &ExtensionAllowlists::default(),
        );
        assert_eq!(got, Ok(target));
    }

    #[test]
    fn readable_refusals() {
        let (_tmp, root, outside) = layout();
        let roots = ready(vec![root.clone()]);
        let lists = ExtensionAllowlists::default();
        let check = |raw: &str, tool: &str| resolve_readable_file_path(raw, &roots, tool, &lists);
        assert_eq!(
            check("../etc/passwd", "send_file").unwrap_err(),
            "Path traversal is not allowed."
        );
        fs::write(outside.join("outside.txt"), "no").unwrap();
        assert_eq!(
            check(outside.join("outside.txt").to_str().unwrap(), "send_file").unwrap_err(),
            "Path is outside allowed roots."
        );
        assert_eq!(
            check("missing.txt", "send_file").unwrap_err(),
            "File not found: missing.txt"
        );
        fs::write(root.join("sticker.txt"), "bad").unwrap();
        assert!(
            check("sticker.txt", "send_sticker")
                .unwrap_err()
                .contains("extension is not allowed")
        );
        // A path below a regular file cannot be resolved.
        assert_eq!(
            check("sticker.txt/x", "send_file").unwrap_err(),
            "File not found: sticker.txt/x"
        );
        fs::create_dir(root.join("sub")).unwrap();
        assert_eq!(
            check("sub", "send_file").unwrap_err(),
            format!("Path is not a file: {}", root.join("sub").display())
        );
        assert_eq!(
            check("  ", "send_file").unwrap_err(),
            "Path must not be empty."
        );
    }

    #[test]
    fn readable_size_limit() {
        let (_tmp, root, _) = layout();
        let big = root.join("big.webp");
        let f = fs::File::create(&big).unwrap();
        f.set_len(10 * 1024 * 1024 + 1).unwrap();
        let got = resolve_readable_file_path(
            "big.webp",
            &ready(vec![root]),
            "send_sticker",
            &ExtensionAllowlists::default(),
        );
        assert_eq!(
            got.unwrap_err(),
            "File is too large for send_sticker: 10485761 bytes (limit: 10485760 bytes)."
        );
    }

    #[test]
    fn file_root_matches_only_itself() {
        let (_tmp, root, _) = layout();
        let file = root.join("only.txt");
        fs::write(&file, "x").unwrap();
        fs::write(root.join("other.txt"), "x").unwrap();
        let roots = ready(vec![file.clone()]);
        let lists = ExtensionAllowlists::default();
        // Relative paths join to the parent of a file root.
        assert_eq!(
            resolve_readable_file_path("only.txt", &roots, "send_file", &lists),
            Ok(file)
        );
        assert_eq!(
            resolve_readable_file_path("other.txt", &roots, "send_file", &lists).unwrap_err(),
            "Path is outside allowed roots."
        );
    }

    #[test]
    fn disabled_without_roots() {
        let roots = EffectiveRoots {
            roots: vec![],
            status: RootsStatus::NotConfigured,
        };
        let lists = ExtensionAllowlists::default();
        assert!(
            resolve_readable_file_path("a.txt", &roots, "send_file", &lists)
                .unwrap_err()
                .contains("cannot use files")
        );
        assert!(
            resolve_writable_file_path(None, "a.bin", &roots, "download_media", &lists, None)
                .unwrap_err()
                .contains("cannot use files")
        );
    }

    #[test]
    fn writable_default_path_uses_download_subdir() {
        let (_tmp, root, _) = layout();
        let roots = ready(vec![root.clone()]);
        let lists = ExtensionAllowlists::default();
        let got = resolve_writable_file_path(
            None,
            "dir/example.bin",
            &roots,
            "download_media",
            &lists,
            None,
        )
        .unwrap();
        assert_eq!(got, root.join("downloads").join("example.bin"));
        assert!(root.join("downloads").is_dir());
        for subdir in ["", " . ", "."] {
            let got = resolve_writable_file_path(
                None,
                "a.bin",
                &roots,
                "download_media",
                &lists,
                Some(subdir),
            )
            .unwrap();
            assert_eq!(got, root.join("a.bin"));
        }
        let got = resolve_writable_file_path(
            Some(" "),
            "a.bin",
            &roots,
            "download_media",
            &lists,
            Some(" Media "),
        )
        .unwrap();
        assert_eq!(got, root.join("Media").join("a.bin"));
    }

    #[test]
    fn writable_skips_subdir_when_root_is_named_like_it() {
        let (_tmp, root, _) = layout();
        let downloads = root.join("Downloads");
        fs::create_dir(&downloads).unwrap();
        let got = resolve_writable_file_path(
            None,
            "a.bin",
            &ready(vec![downloads.clone()]),
            "download_media",
            &ExtensionAllowlists::default(),
            Some("downloads"),
        );
        assert_eq!(got, Ok(downloads.join("a.bin")));
    }

    #[test]
    fn writable_explicit_paths() {
        let (_tmp, root, _) = layout();
        let roots = ready(vec![root.clone()]);
        let lists = ExtensionAllowlists::default();
        let got = resolve_writable_file_path(
            Some("nested/deeper/out.bin"),
            "ignored",
            &roots,
            "download_media",
            &lists,
            None,
        );
        assert_eq!(got, Ok(root.join("nested/deeper/out.bin")));
        assert!(root.join("nested/deeper").is_dir());
        assert_eq!(
            resolve_writable_file_path(Some("a/../b"), "x", &roots, "download_media", &lists, None)
                .unwrap_err(),
            "Path traversal is not allowed."
        );
        assert_eq!(
            resolve_writable_file_path(
                Some("/elsewhere/x"),
                "x",
                &roots,
                "download_media",
                &lists,
                None
            )
            .unwrap_err(),
            "Path is outside allowed roots."
        );
        assert_eq!(
            resolve_writable_file_path(Some("v.mp3"), "x", &roots, "send_voice", &lists, None)
                .unwrap_err(),
            "File extension is not allowed for send_voice. Allowed: .ogg, .opus."
        );
        fs::write(root.join("file"), "x").unwrap();
        assert_eq!(
            resolve_writable_file_path(
                Some("file/x.bin"),
                "x",
                &roots,
                "download_media",
                &lists,
                None
            )
            .unwrap_err(),
            format!("Directory not writable: {}", root.join("file").display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn writable_refuses_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, root, _) = layout();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let got = resolve_writable_file_path(
            Some("locked/a.bin"),
            "x",
            &ready(vec![root]),
            "download_media",
            &ExtensionAllowlists::default(),
            None,
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            got.unwrap_err(),
            format!("Directory not writable: {}", locked.display())
        );
    }

    #[cfg(unix)]
    fn symlinked_layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
        use std::os::unix::fs::symlink;
        let (tmp, root, outside) = layout();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        symlink(outside.join("secret.txt"), root.join("secret_link.txt")).unwrap();
        symlink(&outside, root.join("outside_dir")).unwrap();
        symlink(outside.join("created.bin"), root.join("dangling.bin")).unwrap();
        (tmp, root, outside)
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escapes_are_refused() {
        let (_tmp, root, outside) = symlinked_layout();
        let roots = ready(vec![root.clone()]);
        let lists = ExtensionAllowlists::default();
        for raw in ["secret_link.txt", "outside_dir/secret.txt"] {
            for path in [
                raw.to_owned(),
                root.join(raw).to_string_lossy().into_owned(),
            ] {
                assert_eq!(
                    resolve_readable_file_path(&path, &roots, "send_file", &lists).unwrap_err(),
                    "Path is outside allowed roots."
                );
            }
        }
        for raw in [
            "dangling.bin",
            "outside_dir/new.bin",
            "outside_dir/nested/new.bin",
        ] {
            assert_eq!(
                resolve_writable_file_path(Some(raw), "x", &roots, "download_media", &lists, None)
                    .unwrap_err(),
                "Path is outside allowed roots.",
                "{raw}"
            );
        }
        let mut names: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["secret.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_inside_root_resolve_to_their_target() {
        use std::os::unix::fs::symlink;
        let (_tmp, root, _) = layout();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/file.txt"), "ok").unwrap();
        symlink(root.join("real"), root.join("linked")).unwrap();
        symlink("real", root.join("rel_linked")).unwrap();
        let roots = ready(vec![root.clone()]);
        let lists = ExtensionAllowlists::default();
        assert_eq!(
            resolve_readable_file_path("linked/file.txt", &roots, "send_file", &lists),
            Ok(root.join("real/file.txt"))
        );
        assert_eq!(
            resolve_writable_file_path(
                Some("linked/new.bin"),
                "x",
                &roots,
                "download_media",
                &lists,
                None
            ),
            Ok(root.join("real/new.bin"))
        );
        assert_eq!(
            resolve_lenient(&root.join("rel_linked/missing/./x/../y")),
            root.join("real/missing/y")
        );
    }

    #[cfg(unix)]
    #[test]
    fn lenient_resolution_survives_symlink_loops() {
        use std::os::unix::fs::symlink;
        let (_tmp, root, _) = layout();
        symlink(root.join("b"), root.join("a")).unwrap();
        symlink(root.join("a"), root.join("b")).unwrap();
        assert_eq!(resolve_lenient(&root.join("a/x")).file_name().unwrap(), "x");
    }

    #[test]
    fn lenient_resolution_is_lexical_past_missing_components() {
        let (_tmp, root, _) = layout();
        assert_eq!(
            resolve_lenient(&root.join("missing/../other/./f")),
            root.join("other/f")
        );
        assert!(resolve_lenient(Path::new("rel/x")).is_absolute());
    }

    #[test]
    fn name_and_first_root() {
        assert_eq!(path_name("a/b.bin"), "b.bin");
        assert_eq!(path_name("b.bin/."), "b.bin");
        assert_eq!(path_name(""), "");
        assert_eq!(first_resolution_root(&[]), None);
        let (_tmp, root, _) = layout();
        assert_eq!(
            first_resolution_root(std::slice::from_ref(&root)),
            Some(root.clone())
        );
        assert_eq!(first_resolution_root(&[root.join("nope.txt")]), Some(root));
    }
}
