//! Signed, expiring URLs that move files between the server and a remote client.
//!
//! File-path tools read and write the server's disk, which a client on another machine cannot
//! reach. With `TELEGRAM_MEDIA_BASE_URL` set, `download_media` also returns a URL that serves
//! the downloaded file, and `prepare_upload` returns a URL that accepts one file, which
//! `send_file` and the other sending tools can then read by path. Both are served by this
//! server's own HTTP transport ([`router`]), carry an HMAC over the path and an expiry, and stop
//! working when they expire or the server restarts. Both stay inside the first server allowed
//! root.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, RawQuery};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use futures::StreamExt;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tg_core::files::resolve_lenient;
use tg_core::strconv::{WideInt, parse_int};
use tokio::io::AsyncWriteExt;

/// Route prefix of download URLs.
pub const MEDIA_ROUTE_PREFIX: &str = "/media/";
/// Route prefix of upload URLs.
pub const UPLOAD_ROUTE_PREFIX: &str = "/upload/";
/// Directory under the root that holds the upload slots.
pub const UPLOAD_SUBDIR: &str = "uploads";
/// Lifetime of a URL in seconds.
pub const URL_TTL_SECONDS: i64 = 3600;
/// Upload size limit (`MAX_FILE_BYTES["send_file"]`).
pub const UPLOAD_LIMIT_BYTES: u64 = 200 * 1024 * 1024;

type HmacSha256 = Hmac<Sha256>;

/// Per process: a restart invalidates every URL handed out before it.
fn secret() -> &'static [u8; 32] {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    SECRET.get_or_init(|| {
        let mut key = [0u8; 32];
        if getrandom::fill(&mut key).is_err() {
            // Without system randomness, fall back to the clock and the address space layout so
            // the key is at least not a constant.
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let addr = std::ptr::from_ref(&key) as usize as u128;
            let mixed = (nanos ^ (addr << 64)).to_le_bytes();
            for (k, m) in key.iter_mut().zip(mixed.iter().cycle()) {
                *k = *m;
            }
        }
        key
    })
}

/// Public URL under which clients reach this server, or `None` if unset.
#[must_use]
pub fn base_url() -> Option<String> {
    let raw = std::env::var("TELEGRAM_MEDIA_BASE_URL").unwrap_or_default();
    let trimmed = tg_core::strconv::strip(&raw).trim_end_matches('/');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// The first server allowed root, which holds download links and uploads.
///
/// Read once from the command line and `TELEGRAM_ALLOWED_ROOTS`, the way the file tools read
/// their server roots.
#[must_use]
pub fn first_server_root() -> Option<PathBuf> {
    crate::tools::media::files::server_roots().first().cloned()
}

fn now_secs(now: Option<f64>) -> f64 {
    now.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn signature(kind: &str, rel_path: &str, expires: i64) -> String {
    let Ok(mut mac) = <HmacSha256 as KeyInit>::new_from_slice(secret()) else {
        return String::new();
    };
    mac.update(format!("{kind}\n{rel_path}\n{expires}").as_bytes());
    hex(&mac.finalize().into_bytes())
}

/// Percent-encodes the UTF-8 bytes of `s`, leaving ASCII letters, digits, `_.-~` and `/` as is.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn signed(kind: &str, prefix: &str, rel: &str, now: Option<f64>, base: &str) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let expires = now_secs(now).floor() as i64 + URL_TTL_SECONDS;
    format!(
        "{base}{prefix}{}?expires={expires}&sig={}",
        quote(rel),
        signature(kind, rel, expires)
    )
}

/// True if `path` is a symlink (Windows junctions are reparse points that `symlink_metadata`
/// also reports as links).
fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn verified(kind: &str, rel_path: &str, expires: &str, sig: &str, now: Option<f64>) -> bool {
    let Some(WideInt::Small(expires_at)) = parse_int(expires) else {
        return false;
    };
    #[allow(clippy::cast_precision_loss)]
    if (expires_at as f64) < now_secs(now) {
        return false;
    }
    let expected = signature(kind, rel_path, expires_at);
    constant_time_eq(sig.as_bytes(), expected.as_bytes())
}

/// URL serving a file inside `root`; `None` without a base URL or root, or outside root.
#[must_use]
pub fn download_url(file_path: &Path, root: Option<&Path>, now: Option<f64>) -> Option<String> {
    let base = base_url()?;
    let root = root?;
    let resolved = resolve_lenient(file_path);
    let rel = resolved.strip_prefix(resolve_lenient(root)).ok()?;
    let rel = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    let rel = if rel.is_empty() { ".".to_owned() } else { rel };
    Some(signed("media", MEDIA_ROUTE_PREFIX, &rel, now, &base))
}

/// The path a signed URL names inside `root/subdir`, or `None` when it is unsafe.
///
/// A signed URL may only reach a path inside its base directory, and `accept` decides whether
/// that path may be used: a download needs an existing file, a new upload needs a path that is
/// still free.
fn resolve_signed_path(
    kind: &str,
    signed: (&str, &str, &str),
    root: Option<&Path>,
    accept: fn(&Path) -> bool,
    subdir: &str,
    now: Option<f64>,
) -> Option<PathBuf> {
    let (rel_path, expires, sig) = signed;
    let root = root?;
    if rel_path.contains('\0') || !verified(kind, rel_path, expires, sig, now) {
        return None;
    }
    let base = if subdir.is_empty() {
        resolve_lenient(root)
    } else {
        resolve_lenient(&root.join(subdir))
    };
    let target = resolve_lenient(&base.join(rel_path));
    (target.starts_with(&base) && accept(&target)).then_some(target)
}

/// The file a download URL names, or `None` if it is invalid, expired or gone.
#[must_use]
pub fn resolve_download(
    rel_path: &str,
    expires: &str,
    sig: &str,
    root: Option<&Path>,
    now: Option<f64>,
) -> Option<PathBuf> {
    resolve_signed_path(
        "media",
        (rel_path, expires, sig),
        root,
        Path::is_file,
        "",
        now,
    )
}

/// Where an upload URL writes, or `None` if it is invalid, expired or already used.
#[must_use]
pub fn resolve_upload(
    rel_path: &str,
    expires: &str,
    sig: &str,
    root: Option<&Path>,
    now: Option<f64>,
) -> Option<PathBuf> {
    resolve_signed_path(
        "upload",
        (rel_path, expires, sig),
        root,
        |p| !p.exists(),
        UPLOAD_SUBDIR,
        now,
    )
}

fn clean_slot_entry(entry: &Path) {
    let result = if is_link(entry) || !entry.is_dir() {
        std::fs::remove_file(entry)
    } else {
        std::fs::remove_dir_all(entry)
    };
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::warn!(
                "Permission denied removing upload entry {}: {e}",
                entry.display()
            );
        }
        Err(e) => tracing::warn!("Failed to remove upload entry {}: {e}", entry.display()),
        Ok(()) => {}
    }
}

fn clean_slot(slot: &Path) {
    let result = std::fs::read_dir(slot).and_then(|entries| {
        for entry in entries.flatten() {
            clean_slot_entry(&entry.path());
        }
        std::fs::remove_dir(slot)
    });
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::warn!(
                "Permission denied removing upload slot {}: {e}",
                slot.display()
            );
        }
        Err(e) => tracing::warn!("Failed to remove upload slot {}: {e}", slot.display()),
        Ok(()) => {}
    }
}

/// Delete upload directories modified more than two URL lifetimes ago.
pub fn sweep_expired_uploads(root: &Path, now: Option<f64>) {
    let uploads = root.join(UPLOAD_SUBDIR);
    if is_link(&uploads) || !uploads.is_dir() {
        return;
    }
    #[allow(clippy::cast_precision_loss)]
    let cutoff = now_secs(now) - 2.0 * URL_TTL_SECONDS as f64;
    let slots = match std::fs::read_dir(&uploads) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(
                "Could not read uploads directory {}: {e}",
                uploads.display()
            );
            return;
        }
    };
    for slot in slots.flatten() {
        let slot = slot.path();
        if is_link(&slot) || !slot.is_dir() {
            continue;
        }
        let modified = match std::fs::metadata(&slot).and_then(|m| m.modified()) {
            Ok(t) => t
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!("Could not inspect upload slot {}: {e}", slot.display());
                continue;
            }
        };
        if modified >= cutoff {
            continue;
        }
        clean_slot(&slot);
    }
}

/// One upload slot: the URL that accepts the file and where it lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadSlot {
    /// Signed upload URL.
    pub url: String,
    /// Path the uploaded file is stored at.
    pub file_path: String,
}

/// An upload slot under `root`, or `None` without a base URL, root or name.
#[must_use]
pub fn upload_slot(filename: &str, root: Option<&Path>, now: Option<f64>) -> Option<UploadSlot> {
    let normalized = filename.replace('\\', "/");
    let name = tg_core::strconv::strip(tg_core::files::path_name(&normalized));
    let base = base_url()?;
    let root = root?;
    if matches!(name, "" | "." | "..") || name.chars().any(|c| (c as u32) < 32 || c as u32 == 127) {
        return None;
    }
    sweep_expired_uploads(root, now);
    let mut token = [0u8; 16];
    if getrandom::fill(&mut token).is_err() {
        return None;
    }
    let rel = format!("{}/{name}", hex(&token));
    let file_path = resolve_lenient(root).join(UPLOAD_SUBDIR).join(&rel);
    Some(UploadSlot {
        url: signed("upload", UPLOAD_ROUTE_PREFIX, &rel, now, &base),
        file_path: file_path.to_string_lossy().into_owned(),
    })
}

// ---------------------------------------------------------------------------------------------
// HTTP routes
// ---------------------------------------------------------------------------------------------

/// The `expires` and `sig` query parameters (Starlette `query_params.get(name, "")`: the last
/// value of a repeated name wins, `+` and percent escapes are decoded).
fn query_params(raw: Option<&str>) -> (String, String) {
    let mut expires = String::new();
    let mut sig = String::new();
    for pair in raw.unwrap_or("").split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match unquote_plus(k).as_str() {
            "expires" => expires = unquote_plus(v),
            "sig" => sig = unquote_plus(v),
            _ => {}
        }
    }
    (expires, sig)
}

fn unquote_plus(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok());
                if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(v);
                    i += 2;
                } else {
                    out.push(b);
                }
            }
            _ => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn plain(status: StatusCode, text: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text.to_owned(),
    )
        .into_response()
}

/// Starlette `FileResponse(..., filename=name)` content disposition.
fn content_disposition(name: &str) -> String {
    let quoted = quote(name);
    if quoted == name {
        format!("attachment; filename=\"{name}\"")
    } else {
        format!("attachment; filename*=utf-8''{quoted}")
    }
}

async fn media_file(UrlPath(path): UrlPath<String>, RawQuery(query): RawQuery) -> Response {
    let (expires, sig) = query_params(query.as_deref());
    let root = first_server_root();
    let Some(target) = resolve_download(&path, &expires, &sig, root.as_deref(), None) else {
        return plain(StatusCode::NOT_FOUND, "Not found");
    };
    let Ok(file) = tokio::fs::File::open(&target).await else {
        return plain(StatusCode::NOT_FOUND, "Not found");
    };
    let size = file.metadata().await.map(|m| m.len()).ok();
    let name = target
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mime = crate::tools::media::util::guess_type(&name).unwrap_or("text/plain");
    let stream = futures::stream::unfold(file, |mut file| async move {
        let mut buf = vec![0u8; 64 * 1024];
        match tokio::io::AsyncReadExt::read(&mut file, &mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(buf), file))
            }
            Err(e) => Some((Err(e), file)),
        }
    });
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    let content_type = if mime.starts_with("text/") {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_owned()
    };
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&content_disposition(&name)) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    if let Some(size) = size
        && let Ok(v) = HeaderValue::from_str(&size.to_string())
    {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    response
}

enum UploadFailure {
    TooLarge,
    Io(std::io::Error),
    Body,
}

async fn upload_file_body(
    UrlPath(path): UrlPath<String>,
    RawQuery(query): RawQuery,
    body: Body,
) -> Response {
    let (expires, sig) = query_params(query.as_deref());
    let root = first_server_root();
    let Some(target) = resolve_upload(&path, &expires, &sig, root.as_deref(), None) else {
        return plain(StatusCode::NOT_FOUND, "Not found");
    };
    if let Some(parent) = target.parent() {
        let mut builder = tokio::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        if let Err(e) = builder.create(parent).await {
            tracing::warn!(
                "Could not create upload directory {}: {e}",
                parent.display()
            );
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    }
    let mut partial_name = target.file_name().unwrap_or_default().to_os_string();
    partial_name.push(".part");
    let partial = target.with_file_name(partial_name);
    let mut out = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .await
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return plain(StatusCode::CONFLICT, "Upload already in progress");
        }
        Err(e) => {
            tracing::warn!("Could not open upload file {}: {e}", partial.display());
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    };
    let mut size: u64 = 0;
    let mut stream = body.into_data_stream();
    let result = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| UploadFailure::Body)?;
            size += chunk.len() as u64;
            if size > UPLOAD_LIMIT_BYTES {
                return Err(UploadFailure::TooLarge);
            }
            out.write_all(&chunk).await.map_err(UploadFailure::Io)?;
        }
        out.flush().await.map_err(UploadFailure::Io)
    }
    .await;
    drop(out);
    let failed = |status: StatusCode, text: String| {
        let partial = partial.clone();
        async move {
            let _ = tokio::fs::remove_file(&partial).await;
            plain(status, &text)
        }
    };
    match result {
        Ok(()) => {}
        Err(UploadFailure::TooLarge) => {
            return failed(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("File too large (limit: {UPLOAD_LIMIT_BYTES} bytes)"),
            )
            .await;
        }
        Err(UploadFailure::Body) => {
            return failed(StatusCode::BAD_REQUEST, "Bad Request".to_owned()).await;
        }
        Err(UploadFailure::Io(e)) => {
            tracing::warn!("Could not write upload file {}: {e}", partial.display());
            return failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error".to_owned(),
            )
            .await;
        }
    }
    if let Err(e) = tokio::fs::rename(&partial, &target).await {
        tracing::warn!("Could not store upload file {}: {e}", target.display());
        return failed(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error".to_owned(),
        )
        .await;
    }
    let reply = tg_core::json::dumps_value(&serde_json::json!({
        "file_path": target.to_string_lossy(),
        "size": size,
    }));
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, "application/json")],
        reply,
    )
        .into_response()
}

/// The download (`GET /media/...`) and upload (`PUT /upload/...`) routes, to merge into the
/// HTTP transport's router.
pub fn router() -> Router {
    Router::new()
        .route(&format!("{MEDIA_ROUTE_PREFIX}{{*path}}"), get(media_file))
        .route(
            &format!("{UPLOAD_ROUTE_PREFIX}{{*path}}"),
            put(upload_file_body),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tg-media-links-{tag}-{}-{}",
            std::process::id(),
            hex(&secret()[..4])
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        resolve_lenient(&dir)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn future() -> String {
        (now_secs(None) as i64 + 100).to_string()
    }

    #[test]
    fn quote_matches_reference() {
        assert_eq!(quote("ab/c d.pdf"), "ab/c%20d.pdf");
        assert_eq!(quote("é~_-"), "%C3%A9~_-");
    }

    #[test]
    fn download_resolution_checks_signature_and_path() {
        let root = temp_root("dl");
        let _ = std::fs::write(root.join("doc.pdf"), b"x");
        let exp = future();
        let exp_i: i64 = exp.parse().unwrap_or_default();
        let sig = signature("media", "doc.pdf", exp_i);
        assert_eq!(
            resolve_download("doc.pdf", &exp, &sig, Some(&root), None),
            Some(root.join("doc.pdf"))
        );
        assert_eq!(
            resolve_download("doc.pdf", &exp, "bad", Some(&root), None),
            None
        );
        assert_eq!(resolve_download("doc.pdf", &exp, &sig, None, None), None);
        let upload_sig = signature("upload", "doc.pdf", exp_i);
        assert_eq!(
            resolve_download("doc.pdf", &exp, &upload_sig, Some(&root), None),
            None
        );
        let past = signature("media", "doc.pdf", 10);
        assert_eq!(
            resolve_download("doc.pdf", "10", &past, Some(&root), None),
            None
        );
        let escaping = signature("media", "../secret.txt", exp_i);
        assert_eq!(
            resolve_download("../secret.txt", &exp, &escaping, Some(&root), None),
            None
        );
        let missing = signature("media", "gone.pdf", exp_i);
        assert_eq!(
            resolve_download("gone.pdf", &exp, &missing, Some(&root), None),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn upload_resolution_needs_a_free_path_in_uploads() {
        let root = temp_root("up");
        let uploads = root.join(UPLOAD_SUBDIR).join("slot");
        let _ = std::fs::create_dir_all(&uploads);
        let exp = future();
        let exp_i: i64 = exp.parse().unwrap_or_default();
        let sig = signature("upload", "slot/a.pdf", exp_i);
        assert_eq!(
            resolve_upload("slot/a.pdf", &exp, &sig, Some(&root), None),
            Some(uploads.join("a.pdf"))
        );
        let _ = std::fs::write(uploads.join("a.pdf"), b"x");
        assert_eq!(
            resolve_upload("slot/a.pdf", &exp, &sig, Some(&root), None),
            None
        );
        let escaping = signature("upload", "../a.pdf", exp_i);
        assert_eq!(
            resolve_upload("../a.pdf", &exp, &escaping, Some(&root), None),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_removes_only_old_slots() {
        let root = temp_root("sweep");
        for slot in ["old", "new"] {
            let dir = root.join(UPLOAD_SUBDIR).join(slot);
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join("f.txt"), b"x");
        }
        // Everything is "old" three lifetimes from now.
        #[allow(clippy::cast_precision_loss)]
        let later = now_secs(None) + 3.0 * URL_TTL_SECONDS as f64;
        sweep_expired_uploads(&root, Some(later));
        assert!(!root.join(UPLOAD_SUBDIR).join("old").exists());
        assert!(root.join(UPLOAD_SUBDIR).is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn query_parsing_takes_last_value() {
        let (e, s) = query_params(Some("expires=1&sig=a&sig=b%20c+d"));
        assert_eq!((e.as_str(), s.as_str()), ("1", "b c d"));
    }

    #[test]
    fn disposition_follows_starlette() {
        assert_eq!(
            content_disposition("a.pdf"),
            "attachment; filename=\"a.pdf\""
        );
        assert_eq!(
            content_disposition("a b.pdf"),
            "attachment; filename*=utf-8''a%20b.pdf"
        );
    }
}
