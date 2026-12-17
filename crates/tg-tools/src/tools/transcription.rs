//! Voice and video-note transcription: the `transcribe_voice` tool and what it and `view_video`
//! need (configuration, the engines, the SQLite transcript cache, the per-recording lock, and the
//! timed transcription of a video's sound track).
//!
//! Engines:
//! - `telegram`: `messages.transcribeAudio`, Premium only, re-asked every 2 s (up to 10 times)
//!   while the result is pending.
//! - `groq` / `openai`: one multipart POST to an OpenAI-style `/audio/transcriptions`
//!   endpoint.
//! - `whisper`: a local faster-whisper model. It is not available in this server, so it always
//!   reports that faster-whisper is not installed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tg_client::{Entity, Message, ResolveError};
use tg_core::errors::{CodePrefix, Failure, format_error, is_premium_rpc_error};
use tg_core::policy::PolicyAction;
use tg_core::strconv;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::media;
use super::messages::common::{chat_arg, raw_arg};
use super::messages::read::{allowed_topics, entity_ref};
use super::messages::render::{
    document, dumps, in_allowed_topics, is_transcribable, topic_refusal, voice_duration,
};
use crate::app::{App, Target, account_arg, error_reply, resolve_entity, with_account};
use crate::runtime::Account;

const TOOL: &str = "transcribe_voice";

/// Registers `transcribe_voice`.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register(TOOL, transcribe_voice)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------------------------

const GROQ_TRANSCRIBE_URL: &str = "https://api.groq.com/openai/v1/audio/transcriptions";
const GROQ_MODEL: &str = "whisper-large-v3-turbo";
const OPENAI_DEFAULT_MODEL: &str = "whisper-1";
const HTTP_DEFAULT_TIMEOUT_SECONDS: f64 = 120.0;
const GROQ_DEFAULT_MAX_MB: f64 = 25.0;
const MIB: f64 = 1_048_576.0;
const NOTE: &str = "Machine transcript, not a verbatim quote.";
/// How a video's extracted sound track is uploaded.
const AUDIO_NAME: &str = "audio.flac";
const AUDIO_MIME: &str = "audio/flac";
/// Engines that refuse `verbose_json` answer with one of these; the plain format still works.
const FORMAT_REJECTED: [u16; 4] = [400, 404, 415, 422];

/// `TELEGRAM_TRANSCRIBE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    OnDemand,
    Auto,
}

/// A transcription engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Engine {
    Telegram,
    Groq,
    OpenAi,
    Whisper,
}

/// The accepted engine names, sorted alphabetically.
const ENGINE_NAMES: [&str; 4] = ["groq", "openai", "telegram", "whisper"];

impl Engine {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "telegram" => Some(Self::Telegram),
            "groq" => Some(Self::Groq),
            "openai" => Some(Self::OpenAi),
            "whisper" => Some(Self::Whisper),
            _ => None,
        }
    }

    /// The name, which is also the cache's `source` column.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Groq => "groq",
            Self::OpenAi => "openai",
            Self::Whisper => "whisper",
        }
    }
}

/// The environment variable, with an empty value treated as unset.
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// The environment variable with surrounding whitespace removed; `""` when unset.
fn env_stripped(name: &str) -> String {
    std::env::var(name).map_or_else(|_| String::new(), |v| strconv::strip(&v).to_owned())
}

/// The `TELEGRAM_TRANSCRIBE` mode (default `on-demand`). `Err` is the startup error text.
///
/// # Errors
/// An invalid `TELEGRAM_TRANSCRIBE`.
pub(crate) fn transcribe_mode() -> Result<Mode, String> {
    let raw = std::env::var("TELEGRAM_TRANSCRIBE").unwrap_or_else(|_| "on-demand".to_owned());
    let raw = strconv::lower(strconv::strip(&raw));
    match raw.as_str() {
        "off" => Ok(Mode::Off),
        "on-demand" => Ok(Mode::OnDemand),
        "auto" => Ok(Mode::Auto),
        _ => Err(format!(
            "Invalid TELEGRAM_TRANSCRIBE '{raw}'. Expected one of: auto, off, on-demand."
        )),
    }
}

/// The `TELEGRAM_TRANSCRIBE_ENGINE` engine (default `groq`). `Err` is the startup error text.
///
/// # Errors
/// An invalid `TELEGRAM_TRANSCRIBE_ENGINE`.
pub(crate) fn default_engine() -> Result<Engine, String> {
    let raw = std::env::var("TELEGRAM_TRANSCRIBE_ENGINE").unwrap_or_else(|_| "groq".to_owned());
    let raw = strconv::lower(strconv::strip(&raw));
    Engine::parse(&raw).ok_or_else(|| {
        format!(
            "Invalid TELEGRAM_TRANSCRIBE_ENGINE '{raw}'. Expected one of: {}.",
            ENGINE_NAMES.join(", ")
        )
    })
}

/// Checks the transcription settings at startup; an `Err` ends the server with its text.
///
/// # Errors
/// An invalid `TELEGRAM_TRANSCRIBE` or `TELEGRAM_TRANSCRIBE_ENGINE`.
pub fn validate_config() -> Result<(), String> {
    check_default_engine(transcribe_mode()?, default_engine()?)
}

/// Refuses a default engine that cannot work in this build while transcription is on: the
/// local `whisper` engine would fail on every call.
fn check_default_engine(mode: Mode, engine: Engine) -> Result<(), String> {
    if mode != Mode::Off && engine == Engine::Whisper {
        return Err(
            "TELEGRAM_TRANSCRIBE_ENGINE=whisper is not available in this build (there is no local \
             transcription). Set TELEGRAM_TRANSCRIBE_ENGINE to groq, openai or telegram, or \
             unset it."
                .to_owned(),
        );
    }
    Ok(())
}

/// `TELEGRAM_TRANSCRIBE_LANGUAGE`, lowercased; `None` when unset or blank.
fn transcribe_language() -> Option<String> {
    let raw = strconv::lower(&env_stripped("TELEGRAM_TRANSCRIBE_LANGUAGE"));
    (!raw.is_empty()).then_some(raw)
}

/// A positive float from the environment, else the default.
fn env_float(name: &str, default: f64) -> f64 {
    let raw = env_stripped(name);
    let value = if raw.is_empty() {
        default
    } else {
        strconv::parse_float(&raw).unwrap_or(default)
    };
    if value > 0.0 { value } else { default }
}

/// The transcriptions URL from a base URL or from the full transcriptions URL.
fn endpoint(base: &str) -> String {
    let url = strconv::strip(base).trim_end_matches('/');
    if url.ends_with("/audio/transcriptions") {
        url.to_owned()
    } else {
        format!("{url}/audio/transcriptions")
    }
}

/// Megabytes to bytes, truncated.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn mb_to_bytes(megabytes: f64) -> u64 {
    (megabytes * MIB) as u64
}

/// Settings for one OpenAI-compatible transcription endpoint (`HttpEngineConfig`).
#[derive(Debug, Clone)]
struct HttpEngineConfig {
    engine: Engine,
    label: &'static str,
    url: Option<String>,
    api_key: Option<String>,
    model: String,
    response_format: &'static str,
    max_bytes: u64,
    max_mb_env: &'static str,
    timeout: f64,
}

/// The HTTP settings of an engine: `None` for telegram and whisper.
fn http_engine_config(engine: Engine) -> Option<HttpEngineConfig> {
    let timeout = env_float("TELEGRAM_TRANSCRIBE_TIMEOUT", HTTP_DEFAULT_TIMEOUT_SECONDS);
    match engine {
        Engine::Groq => Some(HttpEngineConfig {
            engine,
            label: "Groq",
            url: Some(GROQ_TRANSCRIBE_URL.to_owned()),
            api_key: env_nonempty("GROQ_API_KEY"),
            model: GROQ_MODEL.to_owned(),
            response_format: "verbose_json",
            max_bytes: mb_to_bytes(env_float(
                "TELEGRAM_TRANSCRIBE_GROQ_MAX_MB",
                GROQ_DEFAULT_MAX_MB,
            )),
            max_mb_env: "TELEGRAM_TRANSCRIBE_GROQ_MAX_MB",
            timeout,
        }),
        Engine::OpenAi => {
            let base = env_stripped("TELEGRAM_TRANSCRIBE_OPENAI_URL");
            let model = env_stripped("TELEGRAM_TRANSCRIBE_OPENAI_MODEL");
            Some(HttpEngineConfig {
                engine,
                label: "OpenAI-compatible",
                url: (!base.is_empty()).then(|| endpoint(&base)),
                api_key: env_nonempty("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY"),
                model: if model.is_empty() {
                    OPENAI_DEFAULT_MODEL.to_owned()
                } else {
                    model
                },
                response_format: "json",
                max_bytes: mb_to_bytes(env_float("TELEGRAM_TRANSCRIBE_OPENAI_MAX_MB", 25.0)),
                max_mb_env: "TELEGRAM_TRANSCRIBE_OPENAI_MAX_MB",
                timeout,
            })
        }
        Engine::Telegram | Engine::Whisper => None,
    }
}

/// The upload ceiling of an HTTP engine in bytes (`http_engine_config(engine).max_bytes`);
/// `None` for telegram and whisper, and for a ceiling of 0.
pub(crate) fn upload_limit(engine: Engine) -> Option<u64> {
    http_engine_config(engine)
        .map(|cfg| cfg.max_bytes)
        .filter(|b| *b > 0)
}

/// Why the engine cannot run, checked before any
/// download. The local whisper engine never can (there is no faster-whisper here).
fn engine_config_error(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::Groq if env_nonempty("GROQ_API_KEY").is_none() => Some(
            "GROQ_API_KEY is not configured on this server. Use another engine or set GROQ_API_KEY.",
        ),
        Engine::OpenAi if env_stripped("TELEGRAM_TRANSCRIBE_OPENAI_URL").is_empty() => Some(
            "TELEGRAM_TRANSCRIBE_OPENAI_URL is not configured on this server. Set it to the base \
             URL of an OpenAI-compatible API (e.g. https://api.openai.com/v1).",
        ),
        Engine::Whisper => Some(
            "Local transcription is not available in this build. Set TELEGRAM_TRANSCRIBE_ENGINE \
             to groq, openai or telegram.",
        ),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// SQLite cache
// ---------------------------------------------------------------------------------------------

/// The folder created inside `TELEGRAM_TRANSCRIPT_CACHE_DIR` for the cache.
const CACHE_SUBDIR: &str = "telegram-mcp-transcripts";

const CREATE_TABLE: &str = "
        CREATE TABLE IF NOT EXISTS transcripts (
            chat_id INTEGER NOT NULL,
            message_id INTEGER NOT NULL,
            source TEXT NOT NULL,
            text TEXT NOT NULL,
            duration INTEGER,
            lang TEXT,
            created_at TEXT NOT NULL,
            PRIMARY KEY (chat_id, message_id, source)
        )
        ";

const MIGRATE_SOURCE_INTO_KEY: &str = "
        ALTER TABLE transcripts RENAME TO transcripts_legacy;
        CREATE TABLE transcripts (
            chat_id INTEGER NOT NULL,
            message_id INTEGER NOT NULL,
            source TEXT NOT NULL,
            text TEXT NOT NULL,
            duration INTEGER,
            lang TEXT,
            created_at TEXT NOT NULL,
            PRIMARY KEY (chat_id, message_id, source)
        );
        INSERT OR IGNORE INTO transcripts
            (chat_id, message_id, source, text, duration, lang, created_at)
        SELECT chat_id, message_id, source, text, duration, lang, created_at
        FROM transcripts_legacy;
        DROP TABLE transcripts_legacy;
        ";

/// A cache failure (file system or SQLite).
#[derive(Debug, thiserror::Error)]
pub(crate) enum CacheError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cache task failed")]
    Join,
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn chmod(_path: &Path, _mode: u32) {}

/// Where the cache lives: a `telegram-mcp-transcripts` folder inside `configured`
/// (`TELEGRAM_TRANSCRIPT_CACHE_DIR`), else `transcripts` in the per-user cache folder
/// (`user_cache`, see [`tg_core::userdirs::cache_dir`]). `None` when neither is known.
fn cache_location(configured: Option<String>, user_cache: Option<PathBuf>) -> Option<PathBuf> {
    match configured {
        Some(raw) => Some(PathBuf::from(raw).join(CACHE_SUBDIR)),
        None => user_cache.map(|d| d.join("transcripts")),
    }
}

/// The cache directory (see [`cache_location`]), created with mode 0700. A folder given in
/// `TELEGRAM_TRANSCRIPT_CACHE_DIR` is created if missing but its mode is left alone; only the
/// cache's own folder inside it is made private.
fn cache_dir() -> Result<PathBuf, CacheError> {
    let user_cache = tg_core::userdirs::cache_dir(|k| std::env::var(k).ok());
    let dir = cache_location(env_nonempty("TELEGRAM_TRANSCRIPT_CACHE_DIR"), user_cache)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no per-user cache folder (HOME is not set); set TELEGRAM_TRANSCRIPT_CACHE_DIR",
            )
        })?;
    std::fs::create_dir_all(&dir)?;
    chmod(&dir, 0o700);
    Ok(dir)
}

/// Opens the cache, creating or migrating the table. Mode 0600.
fn connect() -> Result<rusqlite::Connection, CacheError> {
    let path = cache_dir()?.join("transcripts.db");
    let conn = rusqlite::Connection::open(&path)?;
    conn.execute_batch(CREATE_TABLE)?;
    migrate_source_into_key(&conn)?;
    chmod(&path, 0o600);
    Ok(conn)
}

/// Moves the engine into the primary key: rebuilds a table keyed on `(chat_id, message_id)` alone.
fn migrate_source_into_key(conn: &rusqlite::Connection) -> Result<(), CacheError> {
    let sql: Option<Option<String>> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'transcripts'",
            [],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    let Some(Some(sql)) = sql else {
        return Ok(());
    };
    if sql.is_empty() || sql.contains("PRIMARY KEY (chat_id, message_id, source)") {
        return Ok(());
    }
    conn.execute_batch(MIGRATE_SOURCE_INTO_KEY)?;
    Ok(())
}

/// A cached transcript row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedTranscript {
    pub source: String,
    pub text: String,
    pub duration: Option<i64>,
    pub lang: Option<String>,
    #[allow(dead_code)]
    pub created_at: String,
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CachedTranscript> {
    Ok(CachedTranscript {
        source: row.get(0)?,
        text: row.get(1)?,
        duration: row.get(2)?,
        lang: row.get(3)?,
        created_at: row.get(4)?,
    })
}

pub(crate) fn cached_transcript_blocking(
    chat_id: i64,
    message_id: i64,
    source: Option<&str>,
    default_source: &str,
) -> Result<Option<CachedTranscript>, CacheError> {
    let conn = connect()?;
    let row = if let Some(source) = source {
        conn.query_row(
            "SELECT source, text, duration, lang, created_at FROM transcripts \
             WHERE chat_id = ? AND message_id = ? AND source = ?",
            rusqlite::params![chat_id, message_id, source],
            read_row,
        )
    } else {
        conn.query_row(
            "SELECT source, text, duration, lang, created_at FROM transcripts \
             WHERE chat_id = ? AND message_id = ? \
             ORDER BY source = ? DESC, created_at DESC LIMIT 1",
            rusqlite::params![chat_id, message_id, default_source],
            read_row,
        )
    };
    match row {
        Ok(r) => Ok(Some(r)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The cached transcript of a message. With a source the row of that
/// engine only; without one the default engine's row when there is one, else the newest.
///
/// # Errors
/// The cache cannot be opened or read.
pub(crate) async fn get_cached_transcript(
    chat_id: i64,
    message_id: i64,
    source: Option<Engine>,
) -> Result<Option<CachedTranscript>, CacheError> {
    // An invalid default engine was refused at startup; groq is its default.
    let default_source = default_engine().unwrap_or(Engine::Groq).name();
    tokio::task::spawn_blocking(move || {
        cached_transcript_blocking(
            chat_id,
            message_id,
            source.map(Engine::name),
            default_source,
        )
    })
    .await
    .map_err(|_| CacheError::Join)?
}

/// The current UTC time in ISO 8601 with microseconds and `+00:00`.
fn now_isoformat() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let unix = i64::try_from(now.as_secs()).unwrap_or(0);
    tg_core::time::DateTime::utc(unix, now.subsec_micros()).isoformat()
}

/// Stores a transcript, replacing the row of the same message and engine.
async fn save_transcript(
    chat_id: i64,
    message_id: i64,
    source: Engine,
    text: String,
    duration: Option<i64>,
    lang: Option<String>,
) -> Result<(), CacheError> {
    let created_at = now_isoformat();
    tokio::task::spawn_blocking(move || {
        let conn = connect()?;
        conn.execute(
            "INSERT OR REPLACE INTO transcripts \
             (chat_id, message_id, source, text, duration, lang, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params![
                chat_id,
                message_id,
                source.name(),
                text,
                duration,
                lang,
                created_at
            ],
        )?;
        Ok(())
    })
    .await
    .map_err(|_| CacheError::Join)?
}

// ---------------------------------------------------------------------------------------------
// Engines
// ---------------------------------------------------------------------------------------------

const POLL_ATTEMPTS: u32 = 10;
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// One timed piece of a transcript (`{"start", "end", "text"}`), in seconds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Segment {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) text: String,
}

/// The result of a transcription attempt.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// `{"status": "ok", ...}`.
    Ok {
        text: String,
        lang: Option<String>,
        /// Answered from the cache, without an engine call.
        cached: bool,
        duration: Option<i64>,
        source: String,
        /// Timed pieces of the text; only `transcribe_audio` gives them.
        segments: Vec<Segment>,
    },
    /// Telegram is still transcribing.
    Pending,
    /// The telegram engine needs Premium.
    PremiumRequired,
    /// `{"status": "error", "error": ..., "exception"?: ...}`; `reason: "too_large"` when the
    /// recording is above the upload limit.
    Error {
        /// The error text. Both tools reply with a generic error that does not show it.
        error: String,
        too_large: bool,
        exception: Option<ResolveError>,
    },
}

impl Outcome {
    fn error(error: impl Into<String>) -> Self {
        Self::Error {
            error: error.into(),
            too_large: false,
            exception: None,
        }
    }

    fn ok(text: String, lang: Option<String>) -> Self {
        Self::Ok {
            text,
            lang,
            cached: false,
            duration: None,
            source: String::new(),
            segments: Vec::new(),
        }
    }
}

/// A failure that escapes an engine and reaches the tool's error handler.
#[derive(Debug)]
pub(crate) enum Escaped {
    /// A Telegram request failed.
    Telegram(ResolveError),
    /// The transcript cache failed.
    Cache(#[allow(dead_code)] CacheError),
}

impl From<ResolveError> for Escaped {
    fn from(e: ResolveError) -> Self {
        Self::Telegram(e)
    }
}

impl From<tg_client::Error> for Escaped {
    fn from(e: tg_client::Error) -> Self {
        Self::Telegram(ResolveError::Rpc(e))
    }
}

impl From<CacheError> for Escaped {
    fn from(e: CacheError) -> Self {
        Self::Cache(e)
    }
}

/// Transcribes with Telegram: Premium check, then `messages.transcribeAudio`, asked
/// again every 2 s while the result is pending.
async fn via_telegram(acc: &Account, entity: &Entity, msg: &Message) -> Result<Outcome, Escaped> {
    if !acc.client.get_me().await?.is_some_and(|me| me.premium) {
        return Ok(Outcome::PremiumRequired);
    }
    let peer = match entity.input_peer() {
        Some(p) => p,
        None => acc.client.get_input_entity(entity_ref(entity)).await?,
    };
    let req = functions::messages::TranscribeAudio {
        peer,
        msg_id: msg.id(),
    };
    let fail = |e: tg_client::Error| Outcome::Error {
        error: e.to_string(),
        too_large: false,
        exception: Some(ResolveError::Rpc(e)),
    };
    let mut result = match acc.client.invoke(&req).await {
        Ok(r) => unpack(r),
        Err(e) if e.rpc().is_some_and(|r| is_premium_rpc_error(&r.message)) => {
            return Ok(Outcome::PremiumRequired);
        }
        Err(e) => return Ok(fail(e)),
    };
    let mut attempts = 0;
    while result.pending && attempts < POLL_ATTEMPTS {
        tokio::time::sleep(POLL_INTERVAL).await;
        attempts += 1;
        result = match acc.client.invoke(&req).await {
            Ok(r) => unpack(r),
            Err(e) => return Ok(fail(e)),
        };
    }
    if result.pending {
        return Ok(Outcome::Pending);
    }
    Ok(Outcome::ok(result.text, None))
}

/// `messages.transcribedAudio`.
fn unpack(r: enums::messages::TranscribedAudio) -> types::messages::TranscribedAudio {
    match r {
        enums::messages::TranscribedAudio::TranscribedAudio(r) => *r,
        _ => types::messages::TranscribedAudio {
            pending: false,
            transcription_id: 0,
            text: String::new(),
            trial_remains_num: None,
            trial_remains_until_date: None,
        },
    }
}

/// The `too_large` error for a recording above the engine's upload limit.
#[allow(clippy::cast_precision_loss)]
fn too_large(size: u64, limit: u64, cfg: &HttpEngineConfig) -> Outcome {
    let label = cfg.label;
    Outcome::Error {
        error: format!(
            "recording is {:.1} MB, above the {:.0} MB {label} upload limit. Transcribe it with \
             engine='telegram', or raise {} if the {label} endpoint accepts larger uploads.",
            size as f64 / MIB,
            limit as f64 / MIB,
            cfg.max_mb_env,
        ),
        too_large: true,
        exception: None,
    }
}

/// Downloads the recording's bytes in memory, refused
/// before the download when the declared size is above the limit and after it when the bytes
/// are.
async fn download_audio(
    acc: &Account,
    msg: &Message,
    cfg: Option<&HttpEngineConfig>,
) -> Result<Vec<u8>, Outcome> {
    let Some(doc) = document(msg) else {
        return Err(Outcome::error("empty media download"));
    };
    if let Some(cfg) = cfg
        && let Ok(declared) = u64::try_from(doc.size)
        && declared > cfg.max_bytes
    {
        return Err(too_large(declared, cfg.max_bytes, cfg));
    }
    let data = match media::download_document_bytes(&acc.client, doc, false).await {
        Ok(Some(data)) if !data.is_empty() => data,
        Ok(_) => return Err(Outcome::error("empty media download")),
        Err(e) => return Err(Outcome::error(format!("download failed: {e}"))),
    };
    let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
    if let Some(cfg) = cfg
        && size > cfg.max_bytes
    {
        return Err(too_large(size, cfg.max_bytes, cfg));
    }
    Ok(data)
}

/// The upload file name `voice.<ext>` (`oga` sent as `ogg`) and the MIME type.
fn upload_name(msg: &Message) -> (String, String) {
    let (mime, file_name) = document(msg).map_or((None, None), |d| {
        let name = d.attributes.iter().find_map(|a| match a {
            enums::DocumentAttribute::Filename(f) => Some(f.file_name.as_str()),
            _ => None,
        });
        (Some(d.mime_type.as_str()), name)
    });
    // The MIME type's extension, else the file name's.
    let ext = mime
        .and_then(media::util::guess_extension)
        .map(str::to_owned)
        .or_else(|| file_name.map(splitext_ext).filter(|e| !e.is_empty()));
    let ext = ext.unwrap_or_else(|| "ogg".to_owned());
    let mut ext = ext.trim_start_matches('.').to_owned();
    if strconv::lower(&ext) == "oga" {
        "ogg".clone_into(&mut ext);
    }
    let mime = mime.filter(|m| !m.is_empty()).unwrap_or("audio/ogg");
    (format!("voice.{ext}"), mime.to_owned())
}

/// The extension of a file name, with its dot; leading dots do not count.
fn splitext_ext(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    let stem = base.trim_start_matches('.');
    match stem.rfind('.') {
        Some(i) => stem.get(i..).unwrap_or_default().to_owned(),
        None => String::new(),
    }
}

/// A failed `post_audio` call: the error text and, for an HTTP error status, the status.
#[derive(Debug)]
struct PostError {
    status: Option<u16>,
    message: String,
}

impl std::fmt::Display for PostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl PostError {
    #[expect(clippy::needless_pass_by_value, reason = "used as a map_err callback")]
    fn other(e: impl ToString) -> Self {
        Self {
            status: None,
            message: e.to_string(),
        }
    }
}

/// The parts of one upload besides the engine's settings.
struct Upload<'a> {
    data: &'a [u8],
    filename: &'a str,
    mime: &'a str,
    response_format: &'a str,
    language: Option<&'a str>,
    /// Extra form fields, sent after the others.
    extra: &'a [(&'a str, &'a str)],
}

/// Sends the audio in one multipart POST and returns the JSON reply.
async fn post_audio(
    cfg: &HttpEngineConfig,
    url: &str,
    up: &Upload<'_>,
) -> Result<Value, PostError> {
    let timeout = Duration::try_from_secs_f64(cfg.timeout)
        .unwrap_or(Duration::from_secs_f64(HTTP_DEFAULT_TIMEOUT_SECONDS));
    let client = reqwest::Client::builder()
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(PostError::other)?;
    let mut form = reqwest::multipart::Form::new()
        .text("model", cfg.model.clone())
        .text("response_format", up.response_format.to_owned());
    if let Some(language) = up.language {
        form = form.text("language", language.to_owned());
    }
    for (name, value) in up.extra {
        form = form.text((*name).to_owned(), (*value).to_owned());
    }
    let part = reqwest::multipart::Part::bytes(up.data.to_vec()).file_name(up.filename.to_owned());
    let part = part.mime_str(up.mime).unwrap_or_else(|_| {
        reqwest::multipart::Part::bytes(up.data.to_vec()).file_name(up.filename.to_owned())
    });
    form = form.part("file", part);
    let mut req = client.post(url).multipart(form);
    if let Some(key) = &cfg.api_key {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.map_err(PostError::other)?;
    let status = resp.status();
    if status.is_client_error() || status.is_server_error() {
        let kind = if status.is_client_error() {
            "Client error"
        } else {
            "Server error"
        };
        return Err(PostError {
            status: Some(status.as_u16()),
            message: format!(
                "{kind} '{} {}' for url '{url}'",
                status.as_u16(),
                status.canonical_reason().unwrap_or_default()
            ),
        });
    }
    resp.json::<Value>().await.map_err(PostError::other)
}

/// Transcribes with an OpenAI-compatible endpoint (groq and openai).
async fn via_openai_compatible(acc: &Account, msg: &Message, cfg: &HttpEngineConfig) -> Outcome {
    let Some(url) = cfg.url.as_deref() else {
        return Outcome::error(engine_config_error(cfg.engine).unwrap_or_default());
    };
    let data = match download_audio(acc, msg, Some(cfg)).await {
        Ok(d) => d,
        Err(outcome) => return outcome,
    };
    let (filename, mime) = upload_name(msg);
    let language = transcribe_language();
    let upload = Upload {
        data: &data,
        filename: &filename,
        mime: &mime,
        response_format: cfg.response_format,
        language: language.as_deref(),
        extra: &[],
    };
    let sent = post_audio(cfg, url, &upload).await;
    drop(data);
    let payload = match sent {
        Ok(p) => p,
        Err(e) => return Outcome::error(format!("{} request failed: {e}", cfg.engine.name())),
    };
    let Some(payload) = payload.as_object() else {
        return Outcome::error(format!(
            "{} request failed: unexpected reply",
            cfg.engine.name()
        ));
    };
    let text = match payload.get("text") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => strconv::strip(s).to_owned(),
        Some(_) => {
            return Outcome::error(format!(
                "{} request failed: unexpected reply",
                cfg.engine.name()
            ));
        }
    };
    if text.is_empty() {
        return Outcome::error(format!("empty transcript from {}", cfg.engine.name()));
    }
    let lang = payload
        .get("language")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .or(language);
    Outcome::ok(text, lang)
}

/// Transcribes a message with the given engine, without the cache.
async fn transcribe(
    acc: &Account,
    entity: &Entity,
    msg: &Message,
    engine: Engine,
) -> Result<Outcome, Escaped> {
    match engine {
        Engine::Telegram => via_telegram(acc, entity, msg).await,
        Engine::Groq if env_nonempty("GROQ_API_KEY").is_none() => {
            Ok(Outcome::error("GROQ_API_KEY is not configured"))
        }
        Engine::Whisper => Ok(Outcome::error(
            engine_config_error(Engine::Whisper).unwrap_or_default(),
        )),
        Engine::Groq | Engine::OpenAi => match http_engine_config(engine) {
            Some(cfg) => Ok(via_openai_compatible(acc, msg, &cfg).await),
            None => Ok(Outcome::error(format!(
                "Unknown engine '{}'",
                engine.name()
            ))),
        },
    }
}

/// A JSON number, bool or numeric string as a float; `None` for anything else.
fn parse_float_str(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => strconv::parse_float(s),
        _ => None,
    }
}

/// Whether a JSON value is non-empty and non-zero.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `[{start, end, text}]` from an engine's segment list, pieces without text or times dropped.
/// `None` for malformed input (a text that is not a string, a time that is
/// not a number, a list that is not iterable).
fn segments(raw: Option<&Value>) -> Option<Vec<Segment>> {
    let items = match raw {
        Some(Value::Array(items)) => items,
        // Nothing (`raw or []`), or iterating a string or an object, which gives strings and
        // they have no segment fields.
        None | Some(Value::Null | Value::String(_) | Value::Object(_)) => return Some(Vec::new()),
        Some(v) if !truthy(v) => return Some(Vec::new()),
        Some(_) => return None,
    };
    let mut out = Vec::new();
    for item in items {
        let Value::Object(fields) = item else {
            continue;
        };
        let text = match fields.get("text") {
            Some(v) if truthy(v) => match v {
                Value::String(t) => strconv::strip(t).to_owned(),
                _ => return None,
            },
            _ => String::new(),
        };
        let start = fields.get("start").filter(|v| !v.is_null());
        let end = fields.get("end").filter(|v| !v.is_null());
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        out.push(Segment {
            start: parse_float_str(start)?,
            end: parse_float_str(end)?,
            text,
        });
    }
    Some(out)
}

/// Transcribes audio that is not a Telegram message (a
/// video's sound track, uploaded as FLAC), with per-segment timestamps when the engine gives
/// them. Nothing is cached. The telegram engine only transcribes messages, so it is refused.
pub(crate) async fn transcribe_audio(data: Vec<u8>, engine: Engine) -> Outcome {
    if engine == Engine::Telegram {
        return Outcome::error(
            "the telegram engine only transcribes voice messages and video notes",
        );
    }
    // The local whisper engine stops here: there is no faster-whisper to run.
    if let Some(error) = engine_config_error(engine) {
        return Outcome::error(error);
    }
    let language = transcribe_language();
    let Some(cfg) = http_engine_config(engine) else {
        return Outcome::error(format!("Unknown engine '{}'", engine.name()));
    };
    let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
    if size > cfg.max_bytes {
        return too_large(size, cfg.max_bytes, &cfg);
    }
    let Some(url) = cfg.url.as_deref() else {
        return Outcome::error(engine_config_error(cfg.engine).unwrap_or_default());
    };
    let timed = Upload {
        data: &data,
        filename: AUDIO_NAME,
        mime: AUDIO_MIME,
        response_format: "verbose_json",
        language: language.as_deref(),
        extra: &[("timestamp_granularities[]", "segment")],
    };
    let sent = match post_audio(&cfg, url, &timed).await {
        Err(PostError {
            status: Some(status),
            ..
        }) if FORMAT_REJECTED.contains(&status) && cfg.response_format != "verbose_json" => {
            let plain = Upload {
                response_format: cfg.response_format,
                extra: &[],
                ..timed
            };
            post_audio(&cfg, url, &plain).await
        }
        other => other,
    };
    let engine_name = cfg.engine.name();
    let payload = match sent {
        Ok(p) => p,
        Err(e) => return Outcome::error(format!("{engine_name} request failed: {e}")),
    };
    let Some(payload) = payload.as_object() else {
        return Outcome::error(format!("{engine_name} request failed: unexpected reply"));
    };
    let text = match payload.get("text") {
        Some(v) if truthy(v) => match v {
            Value::String(s) => strconv::strip(s).to_owned(),
            _ => {
                return Outcome::error(format!("{engine_name} request failed: unexpected reply"));
            }
        },
        _ => String::new(),
    };
    if text.is_empty() {
        return Outcome::error(format!("empty transcript from {engine_name}"));
    }
    let Some(segments) = segments(payload.get("segments")) else {
        return Outcome::error(format!("{engine_name} request failed: unexpected reply"));
    };
    let lang = payload
        .get("language")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .or(language);
    Outcome::Ok {
        text,
        lang,
        cached: false,
        duration: None,
        source: String::new(),
        segments,
    }
}

// ---------------------------------------------------------------------------------------------
// One paid call per recording
// ---------------------------------------------------------------------------------------------

type LockKey = (i64, i64, Engine);
type LockEntry = (Arc<tokio::sync::Mutex<()>>, usize);

/// In-flight transcriptions: one lock per (chat, message, engine) while someone holds or waits
/// for it.
static INFLIGHT: Mutex<Option<HashMap<LockKey, LockEntry>>> = Mutex::new(None);

/// Drops the registry entry once its last user is gone.
struct InflightClaim {
    key: LockKey,
}

impl InflightClaim {
    fn acquire(key: LockKey) -> (Self, Arc<tokio::sync::Mutex<()>>) {
        let mut guard = INFLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = guard
            .get_or_insert_with(HashMap::new)
            .entry(key)
            .or_insert_with(|| (Arc::new(tokio::sync::Mutex::new(())), 0));
        entry.1 += 1;
        (Self { key }, Arc::clone(&entry.0))
    }
}

impl Drop for InflightClaim {
    fn drop(&mut self) {
        let mut guard = INFLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(map) = guard.as_mut()
            && let Some(entry) = map.get_mut(&self.key)
        {
            entry.1 = entry.1.saturating_sub(1);
            if entry.1 == 0 {
                map.remove(&self.key);
            }
        }
    }
}

fn cached_result(row: CachedTranscript) -> Outcome {
    Outcome::Ok {
        text: row.text,
        lang: row.lang,
        cached: true,
        duration: row.duration,
        source: row.source,
        segments: Vec::new(),
    }
}

/// Transcribes a message using the cache first, then at most one engine call per
/// (chat, message, engine) at a time; an `ok` result is saved.
///
/// # Errors
/// What escapes the engine, or a cache failure.
pub(crate) async fn transcribe_cached(
    acc: &Account,
    entity: &Entity,
    msg: &Message,
    engine: Engine,
    chat_id: i64,
    duration: Option<i64>,
) -> Result<Outcome, Escaped> {
    let message_id = i64::from(msg.id());
    if let Some(hit) = get_cached_transcript(chat_id, message_id, Some(engine)).await? {
        return Ok(cached_result(hit));
    }
    let (claim, lock) = InflightClaim::acquire((chat_id, message_id, engine));
    let _held = lock.lock().await;
    // A concurrent caller may have paid for this one while this one waited for the lock.
    if let Some(hit) = get_cached_transcript(chat_id, message_id, Some(engine)).await? {
        drop(claim);
        return Ok(cached_result(hit));
    }
    let duration = duration.or_else(|| voice_duration(msg));
    let result = transcribe(acc, entity, msg, engine).await?;
    let result = match result {
        Outcome::Ok { text, lang, .. } => {
            save_transcript(
                chat_id,
                message_id,
                engine,
                text.clone(),
                duration,
                lang.clone(),
            )
            .await?;
            Outcome::Ok {
                text,
                lang,
                cached: false,
                duration,
                source: engine.name().to_owned(),
                segments: Vec::new(),
            }
        }
        other => other,
    };
    drop(claim);
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// transcribe_voice
// ---------------------------------------------------------------------------------------------

/// The generic error reply for a failure that is not a Telegram error.
/// The reply when the telegram engine is asked for on an account without Premium.
const PREMIUM_REQUIRED: &str = "Error: engine='telegram' transcribes with Telegram's own \
     speech recognition, which needs Telegram Premium on this account. Use engine='groq' (needs \
     GROQ_API_KEY) or engine='openai' (needs TELEGRAM_TRANSCRIBE_OPENAI_API_KEY) instead.";

fn other_error() -> String {
    format_error(TOOL, &Failure::Other, CodePrefix::Auto, None, |_, _| {
        String::new()
    })
    .text
}

fn escaped_reply(e: &Escaped) -> String {
    match e {
        Escaped::Telegram(e) => error_reply(TOOL, e),
        Escaped::Cache(_) => other_error(),
    }
}

async fn transcribe_voice(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    let app = ctx.state();
    let args = &args;
    with_account(app, account_arg(args), true, |acc| async move {
        let target = match chat_arg(
            app,
            &acc,
            TOOL,
            "chat_id",
            &raw_arg(args, "chat_id"),
            PolicyAction::Read,
        )
        .await
        {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        body(app, &acc, args, &target).await
    })
    .await
}

/// The `engine` argument: `None` when missing, null or empty (the default engine is used).
fn engine_arg(args: &Args) -> Option<String> {
    match args.raw("engine") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

async fn body(app: &App, acc: &Account, args: &Args, target: &Target) -> Result<String, ToolError> {
    let mode = transcribe_mode().map_err(ToolError::Failed)?;
    if mode == Mode::Off {
        let text = dumps(&json!({
            "transcribed": false,
            "reason": "transcription_disabled",
        }));
        crate::app::record_error(&text);
        return Ok(text);
    }
    let message_id = args
        .raw("message_id")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let entity = match resolve_entity(acc, target).await {
        Ok(e) => e,
        Err(e) => return Ok(error_reply(TOOL, &e)),
    };
    let numeric_chat_id = entity.marked_id().unwrap_or_default();
    let allowed = allowed_topics(app, target, &entity);
    if let Some(topics) = &allowed {
        // The transcript cache is keyed by message, not by topic, so the message is checked
        // before the cache can answer for it.
        let msg = match fetch_message(acc, &entity, message_id).await {
            Ok(m) => m,
            Err(e) => return Ok(error_reply(TOOL, &e)),
        };
        let Some(msg) = msg else {
            return Ok(format!("Error: Message {message_id} not found."));
        };
        if !in_allowed_topics(&msg, &allowed) {
            return Ok(topic_refusal(
                TOOL,
                target,
                topics,
                &format!("Message {message_id}"),
            ));
        }
    }

    let raw_engine = engine_arg(args);
    let chosen = match &raw_engine {
        Some(e) => strconv::lower(strconv::strip(e)),
        None => default_engine()
            .map_err(ToolError::Failed)?
            .name()
            .to_owned(),
    };
    let Some(engine) = Engine::parse(&chosen) else {
        let shown = raw_engine.unwrap_or_else(|| "None".to_owned());
        let accepted = ENGINE_NAMES
            .iter()
            .map(|n| format!("'{n}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(format!(
            "Error: Invalid engine '{shown}'. Use one of: {accepted}."
        ));
    };

    // Pinned to the chosen engine: a cached telegram transcript must not answer a request for
    // any other engine (the native engine drops the last speech segment invisibly).
    match get_cached_transcript(numeric_chat_id, message_id, Some(engine)).await {
        Ok(Some(hit)) => {
            return Ok(dumps(&json!({
                "transcribed": true,
                "cached": true,
                "text": hit.text,
                "source": hit.source,
                "duration": hit.duration,
                "note": NOTE,
            })));
        }
        Ok(None) => {}
        Err(_) => return Ok(other_error()),
    }

    let msg = match fetch_message(acc, &entity, message_id).await {
        Ok(m) => m,
        Err(e) => return Ok(error_reply(TOOL, &e)),
    };
    let Some(msg) = msg else {
        return Ok(format!("Error: Message {message_id} not found."));
    };
    if !is_transcribable(&msg) {
        return Ok(format!(
            "Error: Message {message_id} has no voice message or video note to transcribe."
        ));
    }
    if let Some(error) = engine_config_error(engine) {
        return Ok(format!("Error: {error}"));
    }

    let duration = voice_duration(&msg);
    let result =
        match transcribe_cached(acc, &entity, &msg, engine, numeric_chat_id, duration).await {
            Ok(r) => r,
            Err(e) => return Ok(escaped_reply(&e)),
        };
    Ok(match result {
        Outcome::PremiumRequired => PREMIUM_REQUIRED.to_owned(),
        Outcome::Pending => dumps(&json!({
            "transcribed": false,
            "reason": "pending",
            "duration": duration,
            "detail": "Telegram is still processing this recording. Retry shortly.",
        })),
        Outcome::Error { exception, .. } => match exception {
            Some(e) => error_reply(TOOL, &e),
            None => other_error(),
        },
        Outcome::Ok {
            text,
            cached,
            duration: result_duration,
            source,
            ..
        } => dumps(&json!({
            "transcribed": true,
            "cached": cached,
            "text": text,
            "source": if source.is_empty() { engine.name().to_owned() } else { source },
            "duration": result_duration,
            "note": NOTE,
        })),
    })
}

/// Fetches one message by id. An id outside int32 cannot be serialized,
/// so it fails before anything is sent: a generic error.
async fn fetch_message(
    acc: &Account,
    entity: &Entity,
    id: i64,
) -> Result<Option<Message>, ResolveError> {
    let Ok(id) = i32::try_from(id) else {
        return Err(ResolveError::NotFound(String::new()));
    };
    Ok(acc
        .client
        .get_messages_by_id(Some(entity_ref(entity)), &[id])
        .await?
        .into_iter()
        .next()
        .flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whisper_is_refused_as_the_default_engine() {
        let err = check_default_engine(Mode::OnDemand, Engine::Whisper).unwrap_err();
        assert!(err.contains("TELEGRAM_TRANSCRIBE_ENGINE"), "{err}");
        assert!(check_default_engine(Mode::Auto, Engine::Whisper).is_err());
        // Nothing transcribes when transcription is off.
        assert!(check_default_engine(Mode::Off, Engine::Whisper).is_ok());
        assert!(check_default_engine(Mode::Auto, Engine::Groq).is_ok());
    }

    #[test]
    fn cache_lives_in_the_user_cache_or_a_subfolder_of_the_given_one() {
        let user = Some(PathBuf::from("cache").join("telegram-mcp"));
        assert_eq!(
            cache_location(None, user.clone()),
            Some(
                PathBuf::from("cache")
                    .join("telegram-mcp")
                    .join("transcripts")
            )
        );
        assert_eq!(
            cache_location(Some("shared".into()), user),
            Some(PathBuf::from("shared").join("telegram-mcp-transcripts"))
        );
        assert_eq!(cache_location(None, None), None);
    }

    #[test]
    fn endpoint_accepts_base_or_full_url() {
        assert_eq!(
            endpoint(" https://api.openai.com/v1/ "),
            "https://api.openai.com/v1/audio/transcriptions"
        );
        assert_eq!(
            endpoint("http://h:9000/v1/audio/transcriptions/"),
            "http://h:9000/v1/audio/transcriptions"
        );
    }

    #[test]
    fn splitext_matches_reference() {
        assert_eq!(splitext_ext("a/b.tar.gz"), ".gz");
        assert_eq!(splitext_ext(".bashrc"), "");
        assert_eq!(splitext_ext("voice"), "");
        assert_eq!(splitext_ext("x.OGA"), ".OGA");
    }

    #[test]
    fn segments_follow_reference() {
        let raw = json!([
            {"start": 0, "end": 1.5, "text": " Hello "},
            {"start": 1.5, "end": 2.0, "text": "   "},
            {"start": null, "end": 3.0, "text": "no start"},
            {"start": "3", "end": 4, "text": "string time"},
            "not a segment",
        ]);
        assert_eq!(
            segments(Some(&raw)),
            Some(vec![
                Segment {
                    start: 0.0,
                    end: 1.5,
                    text: "Hello".to_owned()
                },
                Segment {
                    start: 3.0,
                    end: 4.0,
                    text: "string time".to_owned()
                },
            ])
        );
        assert_eq!(segments(None), Some(Vec::new()));
        assert_eq!(segments(Some(&json!({"a": 1}))), Some(Vec::new()));
        assert_eq!(segments(Some(&json!(0))), Some(Vec::new()));
        assert_eq!(segments(Some(&json!(5))), None);
        assert_eq!(
            segments(Some(&json!([{"start": 0, "end": 1, "text": 7}]))),
            None
        );
        assert_eq!(
            segments(Some(&json!([{"start": "x", "end": 1, "text": "a"}]))),
            None
        );
    }

    #[test]
    fn too_large_text() {
        let cfg = HttpEngineConfig {
            engine: Engine::Groq,
            label: "Groq",
            url: None,
            api_key: None,
            model: String::new(),
            response_format: "verbose_json",
            max_bytes: 26_214_400,
            max_mb_env: "TELEGRAM_TRANSCRIBE_GROQ_MAX_MB",
            timeout: 120.0,
        };
        let Outcome::Error {
            error, too_large, ..
        } = too_large(30_000_000, cfg.max_bytes, &cfg)
        else {
            panic!("not an error");
        };
        assert!(too_large);
        assert_eq!(
            error,
            "recording is 28.6 MB, above the 25 MB Groq upload limit. Transcribe it with \
             engine='telegram', or raise TELEGRAM_TRANSCRIBE_GROQ_MAX_MB if \
             the Groq endpoint accepts larger uploads."
        );
    }

    #[test]
    fn cache_schema_reads_reference_rows_and_migrates_legacy_tables() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE transcripts (chat_id INTEGER NOT NULL, message_id INTEGER NOT NULL, \
             source TEXT NOT NULL, text TEXT NOT NULL, duration INTEGER, lang TEXT, \
             created_at TEXT NOT NULL, PRIMARY KEY (chat_id, message_id)); \
             INSERT INTO transcripts VALUES (-100, 5, 'telegram', 'hi', 3, NULL, \
             '2026-01-01T00:00:00+00:00');",
        )
        .unwrap();
        migrate_source_into_key(&conn).unwrap();
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'transcripts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.contains("PRIMARY KEY (chat_id, message_id, source)"));
        let row = conn
            .query_row(
                "SELECT source, text, duration, lang, created_at FROM transcripts",
                [],
                read_row,
            )
            .unwrap();
        assert_eq!(row.text, "hi");
        assert_eq!(row.duration, Some(3));
        assert_eq!(row.lang, None);
    }

    #[test]
    fn isoformat_has_utc_offset() {
        assert!(now_isoformat().ends_with("+00:00"));
    }
}
