//! Error types for the session crate.

use std::path::PathBuf;

use thiserror::Error;

/// Errors from decoding a session string.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum StringSessionError {
    /// The string is empty, so there is nothing to import.
    #[error("the session string is empty")]
    Empty,
    /// The first character is not the supported version `1`.
    #[error("not a valid session string (unsupported version prefix)")]
    BadVersion,
    /// The payload is not valid base64.
    #[error("not a valid session string (bad base64)")]
    Base64,
    /// The decoded payload is neither 263 (IPv4) nor 275 (IPv6) bytes long.
    #[error("not a valid session string (payload is {0} bytes, expected 263 or 275)")]
    BadLength(usize),
    /// Encoding was requested for a session without an auth key.
    #[error("the session has no auth key")]
    NoAuthKey,
}

/// Errors from the hand-written binary record format.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CodecError {
    /// The record ended before all fields were read.
    #[error("record is truncated")]
    Truncated,
    /// The record has bytes after the last field.
    #[error("record has {0} trailing bytes")]
    Trailing(usize),
    /// The record was written by a format version this build does not know.
    #[error("unknown record version {0}")]
    UnknownVersion(u8),
    /// An enum tag or flag byte has a value that is not defined.
    #[error("invalid {what} tag {tag}")]
    InvalidTag {
        /// Which field carried the tag.
        what: &'static str,
        /// The offending value.
        tag: u8,
    },
    /// A string field is not UTF-8.
    #[error("string field is not valid UTF-8")]
    Utf8,
    /// The record does not belong to the key it is stored under.
    #[error("record does not match its key")]
    KeyMismatch,
    /// A field is longer than the format allows.
    #[error("{0} is too long to encode")]
    TooLong(&'static str),
}

/// Errors from loading the at-rest encryption key.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum KeyError {
    /// No configured key source produced a key.
    #[error(
        "no encryption key for the session store: set TELEGRAM_STORE_KEY_FILE to a key file \
         (it is created on first use), or TELEGRAM_STORE_PASSPHRASE to a passphrase"
    )]
    Missing,
    /// The key file exists but could not be read.
    #[error("cannot read key file {path}: {source}")]
    Io {
        /// Key file path.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The key file is readable by other users.
    #[error("key file {path} must not be accessible by group or others (mode {mode:o}, want 600)")]
    Permissions {
        /// Key file path.
        path: PathBuf,
        /// Current permission bits.
        mode: u32,
    },
    /// The key file content is not a 32-byte key.
    #[error("key file {0} does not contain a 32-byte key (raw, hex or base64)")]
    Malformed(PathBuf),
    /// The key could not be derived from the passphrase.
    #[error("cannot derive the store key from the passphrase: {0}")]
    Derive(String),
    /// The system random number generator failed.
    #[error("system random number generator failed")]
    Rng,
}

/// Errors from reading an SQLite `.session` file.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ImportError {
    /// The file does not exist.
    #[error("session file {0} does not exist")]
    NotFound(PathBuf),
    /// SQLite reported an error.
    #[error("cannot read session file {path}: {source}")]
    Sqlite {
        /// Session file path.
        path: PathBuf,
        /// Underlying error.
        source: rusqlite::Error,
    },
    /// The file has no `version` table, so it is not a session file.
    #[error("{0} is not a .session file (no version table)")]
    NotSessionFile(PathBuf),
    /// A column has a value of an unexpected type or range.
    #[error("session file {path}: bad value in {table}.{column}")]
    BadValue {
        /// Session file path.
        path: PathBuf,
        /// Table name.
        table: &'static str,
        /// Column name.
        column: &'static str,
    },
}

/// Errors from the session store.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StoreError {
    /// redb reported an error.
    #[error("session store {path}: {source}")]
    Db {
        /// Store file path.
        path: PathBuf,
        /// Underlying error.
        source: Box<redb::Error>,
    },
    /// A filesystem operation failed.
    #[error("session store {path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The store file is held open by another process or another handle.
    #[error("session store {0} is already open by another process")]
    Locked(PathBuf),
    /// The file failed the integrity check and could not be repaired.
    #[error(
        "session store {path} is corrupt ({detail}); restore it from a backup \
         (files ending in .bak-<version>) or import the session again"
    )]
    Corrupt {
        /// Store file path.
        path: PathBuf,
        /// What failed.
        detail: String,
    },
    /// The file was written by a newer schema than this build supports.
    #[error(
        "session store {path} has schema version {found}, this build supports up to {supported}"
    )]
    SchemaTooNew {
        /// Store file path.
        path: PathBuf,
        /// Version found in the file.
        found: u32,
        /// Highest version this build understands.
        supported: u32,
    },
    /// The configured key is not the key the store was created with.
    #[error(
        "session store {0} cannot be decrypted with the configured key; restore the original \
         key, or log in again / re-import the session into a new store"
    )]
    WrongKey(PathBuf),
    /// An encrypted record failed authentication: the file was modified outside this program.
    #[error("encrypted record {table}/{key} in {path} failed authentication (file was modified)")]
    Tampered {
        /// Store file path.
        path: PathBuf,
        /// Table holding the record.
        table: &'static str,
        /// Record key, printable form.
        key: String,
    },
    /// A record in a table that cannot be rebuilt failed to decode.
    #[error("record {table}/{key} in {path} is invalid: {source}")]
    BadRecord {
        /// Store file path.
        path: PathBuf,
        /// Table holding the record.
        table: &'static str,
        /// Record key, printable form.
        key: String,
        /// Decode error.
        source: CodecError,
    },
    /// The encryption key could not be loaded.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The account label cannot be used as a file name.
    #[error("invalid account label {0:?}")]
    InvalidLabel(String),
    /// The store was shut down or its writer stopped.
    #[error("session store is closed")]
    Closed,
    /// A background task failed to run.
    #[error("session store writer task failed: {0}")]
    Task(String),
}

impl StoreError {
    pub(crate) fn db(path: &std::path::Path, err: impl Into<redb::Error>) -> Self {
        Self::Db {
            path: path.to_path_buf(),
            source: Box::new(err.into()),
        }
    }

    pub(crate) fn io(path: &std::path::Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}
