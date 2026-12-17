//! Per-session file lock that keeps two server processes on one host from connecting the same
//! Telegram session at once.
//!
//! MCP clients sometimes start a new server process before the old one for the same session has
//! exited. Two connections with one auth key trip Telegram's `AuthKeyDuplicatedError`, which can
//! invalidate the session for both. Each process therefore takes an OS file lock (`flock` on
//! Unix, `LockFileEx` on Windows) keyed by the session's identity before it connects. A second
//! process waits a grace period for the lock (covering the "restart replaces the old process"
//! case) and then refuses to connect. The OS drops the lock when the holder exits or is killed,
//! so no stale lock needs cleaning up.
//!
//! `TELEGRAM_SESSION_LOCK=shared` takes the lock in shared mode instead: shared holders coexist,
//! but a shared and an exclusive holder never overlap. The exclusive holder leaves its PID in a
//! `.pid` file next to the lock file so a refused contender can name it. (Windows locks are
//! mandatory: while the lock is held, nobody else can read the lock file itself.)
//!
//! Lock files live in `~/.local/state/telegram-mcp/locks/session-<sha256(identity)[:16]>.lock`.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

/// Grace period used when `TELEGRAM_LOCK_GRACE_SECONDS` is unset or not a number.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(20);
/// Pause between attempts while waiting for a held lock.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Environment variable selecting `exclusive` (default) or `shared` locking.
pub const LOCK_MODE_ENV: &str = "TELEGRAM_SESSION_LOCK";
/// Environment variable with the grace period in seconds.
pub const GRACE_ENV: &str = "TELEGRAM_LOCK_GRACE_SECONDS";

const LOCK_MODES: [&str; 2] = ["exclusive", "shared"];

/// Printed after the error when a session lock is refused.
pub const SESSION_LOCK_HINT: &str = "Another instance of this MCP server already holds this Telegram session (e.g. the client restarted the connector without the old process exiting yet). This instance is exiting instead of connecting a second time, which would risk Telegram invalidating the session for both. Retry once the other instance is gone, or set TELEGRAM_SESSION_LOCK=shared if several instances on this host are meant to share one session (safe when they all reach Telegram from the same IP).";

/// Errors from [`SessionLock`].
#[derive(Debug, thiserror::Error)]
pub enum SessionLockError {
    /// Another process still held the lock when the grace period ended.
    #[error(
        "Another telegram-mcp process is already connected with this session ({}). Refusing to connect a second time to avoid Telegram's AuthKeyDuplicatedError. If that other process already exited, this lock will clear on its own -- retry.",
        held_by(path, *pid)
    )]
    Held {
        /// The lock file.
        path: PathBuf,
        /// PID recorded by the exclusive holder, if any.
        pid: Option<u64>,
    },
    /// The lock directory or file could not be created or opened.
    #[error("{0}")]
    Io(#[from] io::Error),
}

fn held_by(path: &Path, pid: Option<u64>) -> String {
    match pid {
        Some(pid) => format!("lock {} held by PID {pid}", path.display()),
        None => format!("lock held: {}", path.display()),
    }
}

/// `TELEGRAM_SESSION_LOCK`: `exclusive` (default) or `shared`; `Ok(true)` for shared.
///
/// # Errors
/// `Invalid TELEGRAM_SESSION_LOCK '<value>'. Expected one of: exclusive, shared.`, with the value
/// trimmed and lowercased.
pub fn lock_shared(get: impl Fn(&str) -> Option<String>) -> Result<bool, String> {
    let raw = get(LOCK_MODE_ENV)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "exclusive".to_owned());
    let mode = raw.trim().to_lowercase();
    if !LOCK_MODES.contains(&mode.as_str()) {
        return Err(format!(
            "Invalid {LOCK_MODE_ENV} '{mode}'. Expected one of: {}.",
            LOCK_MODES.join(", ")
        ));
    }
    Ok(mode == "shared")
}

/// `TELEGRAM_LOCK_GRACE_SECONDS` as a float; unset or unparsable gives [`DEFAULT_GRACE`].
///
/// `None` means no deadline: infinity, NaN and values too large for a [`Duration`] wait
/// indefinitely. Zero and negative values allow one attempt.
#[must_use]
pub fn lock_grace(get: impl Fn(&str) -> Option<String>) -> Option<Duration> {
    let Some(raw) = get(GRACE_ENV).filter(|v| !v.is_empty()) else {
        return Some(DEFAULT_GRACE);
    };
    let Some(seconds) = parse_float_text(&raw) else {
        return Some(DEFAULT_GRACE);
    };
    if seconds.is_nan() {
        return None;
    }
    if seconds <= 0.0 {
        return Some(Duration::ZERO);
    }
    Duration::try_from_secs_f64(seconds).ok()
}

/// Parses a float: surrounding whitespace is allowed, `_` only between digits.
pub(crate) fn parse_float_text(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.contains('_') {
        let chars: Vec<char> = s.chars().collect();
        let ok = chars.iter().enumerate().all(|(i, &c)| {
            c != '_'
                || (i > 0
                    && chars.get(i - 1).is_some_and(char::is_ascii_digit)
                    && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        });
        if !ok {
            return None;
        }
        return s.replace('_', "").parse().ok();
    }
    s.parse().ok()
}

/// `~/.local/state/telegram-mcp/locks`. The home directory comes from `HOME`, else
/// `USERPROFILE`.
#[must_use]
pub fn default_lock_dir(get: impl Fn(&str) -> Option<String>) -> PathBuf {
    let home = get("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| get("USERPROFILE").filter(|h| !h.is_empty()))
        .unwrap_or_default();
    PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("telegram-mcp")
        .join("locks")
}

/// Identity of a file session: `file:<absolute path of the .session file>`.
///
/// `session_path` is the configured session path; `.session` is appended unless it is already
/// there. Relative paths are resolved against `cwd` and normalised lexically; symlinks are not
/// resolved.
#[must_use]
pub fn file_identity(session_path: &Path, cwd: &Path) -> Vec<u8> {
    let mut name = session_path.as_os_str().as_encoded_bytes().to_vec();
    if !name.ends_with(b".session") {
        name.extend_from_slice(b".session");
    }
    let mut out = b"file:".to_vec();
    out.extend_from_slice(&abspath(&name, cwd));
    out
}

/// Identity of a string session: `string:<session string>`.
#[must_use]
pub fn string_identity(saved: &str) -> Vec<u8> {
    let mut out = b"string:".to_vec();
    out.extend_from_slice(saved.as_bytes());
    out
}

#[cfg(not(windows))]
fn abspath(path: &[u8], cwd: &Path) -> Vec<u8> {
    let joined = if path.starts_with(b"/") {
        path.to_vec()
    } else {
        let mut j = cwd.as_os_str().as_encoded_bytes().to_vec();
        if !j.ends_with(b"/") {
            j.push(b'/');
        }
        j.extend_from_slice(path);
        j
    };
    normpath(&joined)
}

#[cfg(windows)]
fn abspath(path: &[u8], cwd: &Path) -> Vec<u8> {
    // `std::path::absolute` uses GetFullPathNameW.
    let p = PathBuf::from(String::from_utf8_lossy(path).into_owned());
    let joined = if p.is_absolute() { p } else { cwd.join(p) };
    std::path::absolute(&joined)
        .unwrap_or(joined)
        .as_os_str()
        .as_encoded_bytes()
        .to_vec()
}

/// Lexical POSIX path normalisation: drops `.` segments and folds `..` into the parent.
#[cfg(not(windows))]
fn normpath(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let initial: &[u8] = if path.starts_with(b"//") && !path.starts_with(b"///") {
        b"//"
    } else if path.starts_with(b"/") {
        b"/"
    } else {
        b""
    };
    let mut comps: Vec<&[u8]> = Vec::new();
    for comp in path.split(|&b| b == b'/') {
        if comp.is_empty() || comp == b"." {
            continue;
        }
        let last_is_dotdot = comps.last().is_some_and(|c| *c == b"..");
        if comp != b".." || (initial.is_empty() && comps.is_empty()) || last_is_dotdot {
            comps.push(comp);
        } else {
            comps.pop();
        }
    }
    let mut out = initial.to_vec();
    out.extend_from_slice(&comps.join(&b'/'));
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

/// Lock file name for an identity: `session-<first 16 hex digits of sha256>.lock`.
#[must_use]
pub fn lock_file_name(identity: &[u8]) -> String {
    let digest = Sha256::digest(identity);
    let mut name = String::from("session-");
    for b in digest.iter().take(8) {
        let _ = write!(name, "{b:02x}");
    }
    name.push_str(".lock");
    name
}

/// An OS-released lock on one Telegram session, held until [`SessionLock::release`], drop, or
/// process exit.
#[derive(Debug)]
pub struct SessionLock {
    path: PathBuf,
    file: Option<File>,
}

impl SessionLock {
    /// Prepares the lock for `identity` in `lock_dir`, creating the directory (mode 0700) if
    /// needed. Does not take the lock.
    ///
    /// # Errors
    /// The directory cannot be created.
    pub fn new(identity: &[u8], lock_dir: &Path) -> io::Result<Self> {
        create_private_dir(lock_dir)?;
        Ok(Self {
            path: lock_dir.join(lock_file_name(identity)),
            file: None,
        })
    }

    /// The lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether this value holds the lock.
    #[must_use]
    pub fn is_held(&self) -> bool {
        self.file.is_some()
    }

    /// Takes the lock, retrying every `poll` until `grace` has passed (`None`: no deadline).
    ///
    /// Blocks the calling thread; run it on a blocking thread from async code. The first
    /// attempt is made even with a zero grace period, and the last sleep is cut short so a
    /// refusal lands at the deadline. Calling it while already holding the lock does nothing.
    ///
    /// # Errors
    /// [`SessionLockError::Held`] once the grace period has passed with the lock still held
    /// elsewhere; [`SessionLockError::Io`] if the lock file cannot be opened.
    pub fn acquire(
        &mut self,
        grace: Option<Duration>,
        poll: Duration,
        shared: bool,
    ) -> Result<(), SessionLockError> {
        if self.file.is_some() {
            return Ok(());
        }
        let deadline = grace.and_then(|g| Instant::now().checked_add(g));
        loop {
            if let Some(file) = try_lock_file(&self.path, shared)? {
                record_holder(&self.path, shared);
                self.file = Some(file);
                return Ok(());
            }
            let pause = match deadline {
                Some(deadline) => {
                    if Instant::now() >= deadline {
                        return Err(SessionLockError::Held {
                            path: self.path.clone(),
                            pid: self.holder_pid(),
                        });
                    }
                    poll.min(deadline.saturating_duration_since(Instant::now()))
                }
                None => poll,
            };
            std::thread::sleep(pause);
        }
    }

    /// Clears the recorded PID, unlocks and closes the file. Does nothing when not held.
    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            clear_holder(&self.path);
            let _ = fs4::FileExt::unlock(&file);
        }
    }

    /// PID left by the current exclusive holder, if any. Shared holders record nothing.
    #[must_use]
    pub fn holder_pid(&self) -> Option<u64> {
        read_holder_pid(&pid_path(&self.path))
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Opens (creating if needed) and locks `path` without blocking; `None` if another holder
/// conflicts. Any locking failure counts as a conflict; only a failure
/// to open the file is an error.
fn try_lock_file(path: &Path, shared: bool) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let locked = if shared {
        fs4::FileExt::try_lock_shared(&file)
    } else {
        fs4::FileExt::try_lock(&file)
    };
    Ok(locked.ok().map(|()| file))
}

/// Where the holder's PID is kept: `<lock file>.pid`. Not in the lock file itself, which
/// Windows does not let anyone else read while it is locked.
fn pid_path(lock: &Path) -> PathBuf {
    let mut name = OsString::from(lock.as_os_str());
    name.push(".pid");
    PathBuf::from(name)
}

/// Exclusive holders write their PID; shared holders wipe what an earlier exclusive holder left.
/// Only a lock holder writes or removes the file, so it always describes the current holder
/// (or an earlier one that was killed, until the next holder takes over).
fn record_holder(lock: &Path, shared: bool) {
    if shared {
        clear_holder(lock);
    } else {
        let _ = std::fs::write(pid_path(lock), std::process::id().to_string());
    }
}

fn clear_holder(lock: &Path) {
    let _ = std::fs::remove_file(pid_path(lock));
}

fn read_holder_pid(path: &Path) -> Option<u64> {
    let mut buf = Vec::with_capacity(64);
    File::open(path).ok()?.take(64).read_to_end(&mut buf).ok()?;
    // ASCII whitespace and the 0x1c..=0x1f separators.
    let first = buf
        .split(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c | 0x1c..=0x1f))
        .find(|t| !t.is_empty())?;
    if !first.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(first)
        .ok()?
        .parse::<u64>()
        .ok()
        .filter(|&pid| pid > 0)
}

/// Creates `dir` (mode 0700) and its missing parents; an existing directory is fine.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    let builder = {
        let mut b = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    match builder.create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        other => other,
    }
}

/// Lock files of the held `TELEGRAM_SESSION_STRINGS` slots, kept open until the process exits.
static POOL_SLOTS: std::sync::Mutex<Vec<File>> = std::sync::Mutex::new(Vec::new());

/// Claims the first pool entry that no live process holds, through a
/// lock file in `<lock root>/session-locks` named after the entry's SHA-1, and returns its
/// 0-based index. The lock is kept until the process exits.
///
/// # Errors
/// Every entry is claimed by another process, or the lock directory cannot
/// be created.
pub fn claim_pool_slot(pool: &[String], lock_root: &Path) -> Result<usize, String> {
    let dir = lock_root.join("session-locks");
    create_private_dir(&dir).map_err(|e| e.to_string())?;
    for (idx, session) in pool.iter().enumerate() {
        let digest = sha1::Sha1::digest(session.as_bytes());
        let mut name = String::from("session-");
        for b in digest.iter().take(8) {
            let _ = write!(name, "{b:02x}");
        }
        name.push_str(".lock");
        let Ok(Some(file)) = try_lock_file(&dir.join(name), false) else {
            continue;
        };
        {
            let mut f = &file;
            let _ = f
                .set_len(0)
                .and_then(|()| f.seek(SeekFrom::Start(0)))
                .and_then(|_| writeln!(f, "pid={}", std::process::id()))
                .and_then(|()| f.flush());
        }
        if let Ok(mut held) = POOL_SLOTS.lock() {
            held.push(file);
        }
        return Ok(idx);
    }
    Err(format!(
        "All {} pooled Telegram session(s) are already claimed by other live clients, so this \
         one has no session to use. Add another session to TELEGRAM_SESSION_STRINGS (generate \
         it with `telegram-mcp-login`) \u{2014} one slot per concurrent client \
         \u{2014} or stop one of the other clients.",
        pool.len()
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const SHORT: Duration = Duration::from_millis(20);

    fn env(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let pairs = pairs.to_vec();
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn second_lock_on_same_identity_is_refused_after_grace() {
        let dir = tempfile::tempdir().unwrap();
        let locks = dir.path().join("locks");
        let mut first = SessionLock::new(b"string:abc", &locks).unwrap();
        first.acquire(Some(Duration::ZERO), SHORT, false).unwrap();
        assert!(first.is_held());

        let mut second = SessionLock::new(b"string:abc", &locks).unwrap();
        assert_eq!(second.path(), first.path());
        let started = Instant::now();
        let err = second
            .acquire(Some(Duration::from_millis(150)), SHORT, false)
            .unwrap_err();
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(150), "{waited:?}");
        assert!(waited < Duration::from_secs(2), "{waited:?}");
        assert!(!second.is_held());
        let pid = u64::from(std::process::id());
        assert_eq!(
            err.to_string(),
            format!(
                "Another telegram-mcp process is already connected with this session (lock {} held by PID {pid}). Refusing to connect a second time to avoid Telegram's AuthKeyDuplicatedError. If that other process already exited, this lock will clear on its own -- retry.",
                first.path().display()
            )
        );

        // A different identity is independent.
        let mut other = SessionLock::new(b"string:xyz", &locks).unwrap();
        other.acquire(Some(Duration::ZERO), SHORT, false).unwrap();

        // Released: the PID is cleared and the next contender gets in.
        first.release();
        assert_eq!(first.holder_pid(), None);
        assert!(!pid_path(first.path()).exists());
        second.acquire(Some(Duration::ZERO), SHORT, false).unwrap();
        assert!(second.is_held());
    }

    #[test]
    fn waiting_contender_gets_the_lock_when_the_holder_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = SessionLock::new(b"file:/x.session", dir.path()).unwrap();
        first.acquire(None, SHORT, false).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(first);
        });
        let mut second = SessionLock::new(b"file:/x.session", dir.path()).unwrap();
        second
            .acquire(Some(Duration::from_secs(5)), SHORT, false)
            .unwrap();
        releaser.join().unwrap();
        assert_eq!(second.holder_pid(), Some(u64::from(std::process::id())));
    }

    #[test]
    fn shared_and_exclusive_never_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let id = b"string:shared";
        let mut a = SessionLock::new(id, dir.path()).unwrap();
        let mut b = SessionLock::new(id, dir.path()).unwrap();
        let mut c = SessionLock::new(id, dir.path()).unwrap();
        a.acquire(Some(Duration::ZERO), SHORT, true).unwrap();
        b.acquire(Some(Duration::ZERO), SHORT, true).unwrap();
        let err = c.acquire(Some(Duration::ZERO), SHORT, false).unwrap_err();
        // Shared holders record no PID.
        assert!(
            err.to_string()
                .contains(&format!("(lock held: {})", c.path().display()))
        );
        a.release();
        b.release();
        c.acquire(Some(Duration::ZERO), SHORT, false).unwrap();
        assert!(a.acquire(Some(Duration::ZERO), SHORT, true).is_err());
    }

    #[test]
    fn lock_file_naming_matches_reference() {
        // hashlib.sha256(b"string:abc").hexdigest()[:16]
        assert_eq!(
            lock_file_name(b"string:abc"),
            "session-f646a8d0c76172e3.lock"
        );
        assert_eq!(
            default_lock_dir(env(&[("HOME", "/home/u")])),
            PathBuf::from("/home/u/.local/state/telegram-mcp/locks")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn file_identity_is_the_absolute_session_path() {
        let cwd = Path::new("/work/dir");
        assert_eq!(
            file_identity(Path::new("telegram_session"), cwd),
            b"file:/work/dir/telegram_session.session"
        );
        assert_eq!(
            file_identity(Path::new("../a/./b.session"), cwd),
            b"file:/work/a/b.session"
        );
        assert_eq!(
            file_identity(Path::new("//srv//x"), cwd),
            b"file://srv/x.session"
        );
        assert_eq!(
            file_identity(Path::new("/../../x"), cwd),
            b"file:/x.session"
        );
        assert_eq!(string_identity("1AAA"), b"string:1AAA");
    }

    #[test]
    fn lock_mode_toggle() {
        assert_eq!(lock_shared(env(&[])), Ok(false));
        assert_eq!(lock_shared(env(&[(LOCK_MODE_ENV, "")])), Ok(false));
        assert_eq!(lock_shared(env(&[(LOCK_MODE_ENV, " Shared ")])), Ok(true));
        assert_eq!(lock_shared(env(&[(LOCK_MODE_ENV, "EXCLUSIVE")])), Ok(false));
        assert_eq!(
            lock_shared(env(&[(LOCK_MODE_ENV, " Both ")])),
            Err("Invalid TELEGRAM_SESSION_LOCK 'both'. Expected one of: exclusive, shared.".into())
        );
        assert_eq!(
            lock_shared(env(&[(LOCK_MODE_ENV, "  ")])),
            Err("Invalid TELEGRAM_SESSION_LOCK ''. Expected one of: exclusive, shared.".into())
        );
    }

    #[test]
    fn grace_parsing_follows_reference_float() {
        let g = |v: &'static str| lock_grace(env(&[(GRACE_ENV, v)]));
        assert_eq!(lock_grace(env(&[])), Some(DEFAULT_GRACE));
        assert_eq!(g(""), Some(DEFAULT_GRACE));
        assert_eq!(g("abc"), Some(DEFAULT_GRACE));
        assert_eq!(g("  "), Some(DEFAULT_GRACE));
        assert_eq!(g(" 2.5 "), Some(Duration::from_millis(2500)));
        assert_eq!(g("1_0"), Some(Duration::from_secs(10)));
        assert_eq!(g("1__0"), Some(DEFAULT_GRACE));
        assert_eq!(g("_1"), Some(DEFAULT_GRACE));
        assert_eq!(g("1e1"), Some(Duration::from_secs(10)));
        assert_eq!(g("0"), Some(Duration::ZERO));
        assert_eq!(g("-3"), Some(Duration::ZERO));
        assert_eq!(g("-inf"), Some(Duration::ZERO));
        assert_eq!(g("inf"), None);
        assert_eq!(g("NaN"), None);
        assert_eq!(g("1e300"), None);
    }

    #[test]
    fn holder_pid_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.lock");
        for (content, want) in [
            ("1234", Some(1234)),
            ("  77 junk", Some(77)),
            ("0", None),
            ("-5", None),
            ("abc", None),
            ("", None),
        ] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(read_holder_pid(&path), want, "{content:?}");
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read_holder_pid(&path), None);
    }

    #[test]
    fn pool_slots_are_claimed_once_each() {
        let dir = tempfile::tempdir().unwrap();
        let pool = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(claim_pool_slot(&pool, dir.path()), Ok(0));
        assert!(
            dir.path()
                .join("session-locks")
                .join("session-86f7e437faa5a7fc.lock")
                .is_file()
        );
        assert_eq!(claim_pool_slot(&pool, dir.path()), Ok(1));
        let err = claim_pool_slot(&pool, dir.path()).unwrap_err();
        assert!(err.starts_with(
            "All 2 pooled Telegram session(s) are already claimed by other live clients"
        ));
        assert!(err.contains("client \u{2014} or stop"));
    }
}
