//! Encryption at rest for secret records (auth keys, salts, login tokens).
//!
//! Each secret value is sealed with ChaCha20-Poly1305 under a 32-byte store key, with a fresh
//! random 12-byte nonce. The table name and record key are bound as associated data, so a
//! sealed value cannot be moved to another record without failing authentication.
//!
//! Sealed layout: `version (1) || nonce (12) || ciphertext || tag (16)`.
//!
//! The store key comes from a [`KeyProvider`]. [`KeyChain::from_env`] builds the standard
//! chain: `TELEGRAM_STORE_KEY_FILE`, then `TELEGRAM_STORE_PASSPHRASE`. The OS keychain source
//! plugs in as another provider.

use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use zeroize::{Zeroize, Zeroizing};

use crate::error::KeyError;

const SEALED_VERSION: u8 = 1;
const NONCE_LEN: usize = 12;

/// A 32-byte store encryption key. Wiped on drop and never printed.
#[derive(Clone)]
pub struct StoreKey(Zeroizing<[u8; 32]>);

impl StoreKey {
    /// Wraps raw key bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Generates a random key from the system RNG.
    ///
    /// # Errors
    /// [`KeyError::Rng`] if the system RNG fails.
    pub fn generate() -> Result<Self, KeyError> {
        let mut bytes = Zeroizing::new([0_u8; 32]);
        getrandom::fill(bytes.as_mut_slice()).map_err(|_| KeyError::Rng)?;
        Ok(Self(bytes))
    }

    /// Parses key material: exactly 32 raw bytes, 64 hex characters, or base64 of 32 bytes.
    /// Surrounding whitespace is ignored for the text forms.
    #[must_use]
    pub fn parse(raw: &[u8]) -> Option<Self> {
        if let Ok(bytes) = <[u8; 32]>::try_from(raw) {
            return Some(Self::from_bytes(bytes));
        }
        let text = std::str::from_utf8(raw).ok()?.trim();
        if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut out = Zeroizing::new([0_u8; 32]);
            for (dst, pair) in out.iter_mut().zip(text.as_bytes().chunks(2)) {
                let s = std::str::from_utf8(pair).ok()?;
                *dst = u8::from_str_radix(s, 16).ok()?;
            }
            return Some(Self(out));
        }
        let mut decoded = Zeroizing::new(
            base64::engine::general_purpose::STANDARD
                .decode(text)
                .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(text))
                .ok()?,
        );
        let bytes = <[u8; 32]>::try_from(decoded.as_slice()).ok();
        decoded.zeroize();
        bytes.map(Self::from_bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for StoreKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoreKey(***)")
    }
}

/// What a key provider knows about the store asking for a key.
#[derive(Debug, Clone, Copy)]
pub struct KeyContext<'a> {
    /// Account label the store belongs to.
    pub account: &'a str,
    /// Path of the store file.
    pub store_path: &'a Path,
    /// Random per-store id, usable as a KDF salt.
    pub store_id: &'a [u8; 16],
    /// `true` when the store is being created, so a provider may create a new key.
    pub creating: bool,
}

/// A source of the store encryption key.
pub trait KeyProvider: Send + Sync + fmt::Debug {
    /// Returns the key, `Ok(None)` if this source is not configured, or an error if it is
    /// configured but unusable.
    ///
    /// # Errors
    /// [`KeyError`] when the source exists but cannot produce a key.
    fn load(&self, ctx: &KeyContext<'_>) -> Result<Option<StoreKey>, KeyError>;
}

/// A fixed key held in memory. Meant for tests and for callers that manage keys themselves.
#[derive(Debug, Clone)]
pub struct StaticKey(pub StoreKey);

impl KeyProvider for StaticKey {
    fn load(&self, _ctx: &KeyContext<'_>) -> Result<Option<StoreKey>, KeyError> {
        Ok(Some(self.0.clone()))
    }
}

/// A key stored in a file that only the owner can read (mode 0600).
///
/// When the store is being created and the file does not exist yet, a random key is generated
/// and written to it. For an existing store a missing file is an error.
#[derive(Debug, Clone)]
pub struct KeyFile {
    path: PathBuf,
}

impl KeyFile {
    /// A provider reading the given file.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn create(&self) -> Result<StoreKey, KeyError> {
        let key = StoreKey::generate()?;
        let io = |source| KeyError::Io {
            path: self.path.clone(),
            source,
        };
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path).map_err(io)?;
        tg_perms::restrict_or_warn(&self.path);
        let mut hex = Zeroizing::new(String::with_capacity(65));
        for b in key.as_bytes() {
            hex.push(char::from_digit(u32::from(b >> 4), 16).unwrap_or('0'));
            hex.push(char::from_digit(u32::from(b & 0x0f), 16).unwrap_or('0'));
        }
        hex.push('\n');
        file.write_all(hex.as_bytes()).map_err(io)?;
        file.sync_all().map_err(io)?;
        Ok(key)
    }
}

impl KeyProvider for KeyFile {
    fn load(&self, ctx: &KeyContext<'_>) -> Result<Option<StoreKey>, KeyError> {
        let io = |source| KeyError::Io {
            path: self.path.clone(),
            source,
        };
        let meta = match std::fs::metadata(&self.path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && ctx.creating => {
                return self.create().map(Some);
            }
            Err(e) => return Err(io(e)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(KeyError::Permissions {
                    path: self.path.clone(),
                    mode,
                });
            }
        }
        #[cfg(not(unix))]
        let _ = meta;
        let raw = Zeroizing::new(std::fs::read(&self.path).map_err(io)?);
        StoreKey::parse(&raw)
            .map(Some)
            .ok_or_else(|| KeyError::Malformed(self.path.clone()))
    }
}

/// Argon2id memory cost in KiB (64 MiB). With the two costs below, this is the second
/// recommended option of RFC 9106. Existing stores depend on these values: changing any of
/// them makes every store created with a passphrase unreadable.
const ARGON2_MEMORY_KIB: u32 = 64 * 1024;
/// Argon2id passes over the memory.
const ARGON2_PASSES: u32 = 3;
/// Argon2id lanes.
const ARGON2_LANES: u32 = 4;

/// A key derived from a passphrase with Argon2id, salted with the store id.
///
/// Nothing derived from the passphrase is written down, so a store cannot be opened without
/// it. The passphrase is used byte for byte, wiped on drop and never printed.
#[derive(Clone)]
pub struct Passphrase(Zeroizing<String>);

impl Passphrase {
    /// A provider deriving keys from the given passphrase.
    #[must_use]
    pub fn new(passphrase: impl Into<String>) -> Self {
        Self(Zeroizing::new(passphrase.into()))
    }
}

impl fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Passphrase(***)")
    }
}

impl KeyProvider for Passphrase {
    fn load(&self, ctx: &KeyContext<'_>) -> Result<Option<StoreKey>, KeyError> {
        let params = Params::new(ARGON2_MEMORY_KIB, ARGON2_PASSES, ARGON2_LANES, Some(32))
            .map_err(|e| KeyError::Derive(e.to_string()))?;
        let mut key = Zeroizing::new([0_u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(self.0.as_bytes(), ctx.store_id, key.as_mut_slice())
            .map_err(|e| KeyError::Derive(e.to_string()))?;
        Ok(Some(StoreKey(key)))
    }
}

/// Tries providers in order and returns the first key found.
#[derive(Debug, Default)]
pub struct KeyChain {
    providers: Vec<Box<dyn KeyProvider>>,
}

/// Environment variable naming the key file.
pub const KEY_FILE_ENV: &str = "TELEGRAM_STORE_KEY_FILE";
/// Environment variable holding the passphrase for argon2id key derivation.
pub const PASSPHRASE_ENV: &str = "TELEGRAM_STORE_PASSPHRASE";

impl KeyChain {
    /// An empty chain.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a provider.
    #[must_use]
    pub fn with(mut self, provider: impl KeyProvider + 'static) -> Self {
        self.providers.push(Box::new(provider));
        self
    }

    /// Builds the standard chain from the process environment, see [`Self::from_env_with`].
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_with(|name| std::env::var(name).ok())
    }

    /// Builds the standard chain from an environment lookup function:
    /// `TELEGRAM_STORE_KEY_FILE` first, then `TELEGRAM_STORE_PASSPHRASE`. Empty values count as
    /// unset. When both are set the key file is used, with a warning that the passphrase is not.
    #[must_use]
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
        let mut chain = Self::new();
        if let Some(path) = set(KEY_FILE_ENV) {
            chain = chain.with(KeyFile::new(path.trim()));
        }
        if let Some(passphrase) = set(PASSPHRASE_ENV) {
            if !chain.providers.is_empty() {
                tracing::warn!("{KEY_FILE_ENV} is set, so {PASSPHRASE_ENV} is not used");
            }
            chain = chain.with(Passphrase::new(passphrase));
        }
        chain
    }
}

impl KeyProvider for KeyChain {
    fn load(&self, ctx: &KeyContext<'_>) -> Result<Option<StoreKey>, KeyError> {
        for provider in &self.providers {
            if let Some(key) = provider.load(ctx)? {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }
}

/// Seals and opens secret records.
pub(crate) struct Cipher {
    aead: ChaCha20Poly1305,
}

impl Cipher {
    pub(crate) fn new(key: &StoreKey) -> Self {
        let key = Key::from(*key.as_bytes());
        Self {
            aead: ChaCha20Poly1305::new(&key),
        }
    }

    /// Associated data for a record: table name, a zero byte, then the record key.
    pub(crate) fn aad(table: &str, key: &[u8]) -> Vec<u8> {
        let mut aad = Vec::with_capacity(table.len().saturating_add(key.len()).saturating_add(1));
        aad.extend_from_slice(table.as_bytes());
        aad.push(0);
        aad.extend_from_slice(key);
        aad
    }

    pub(crate) fn seal(&self, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, KeyError> {
        let mut nonce = [0_u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|_| KeyError::Rng)?;
        let ciphertext = self
            .aead
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| KeyError::Rng)?;
        let mut out =
            Vec::with_capacity(ciphertext.len().saturating_add(NONCE_LEN).saturating_add(1));
        out.push(SEALED_VERSION);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Returns `None` if the value is malformed or fails authentication.
    pub(crate) fn open(&self, aad: &[u8], sealed: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let (&version, rest) = sealed.split_first()?;
        if version != SEALED_VERSION {
            return None;
        }
        let (nonce, ciphertext) = rest.split_at_checked(NONCE_LEN)?;
        let nonce = <[u8; NONCE_LEN]>::try_from(nonce).ok()?;
        self.aead
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .ok()
            .map(Zeroizing::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(path: &'a Path, id: &'a [u8; 16], creating: bool) -> KeyContext<'a> {
        KeyContext {
            account: "default",
            store_path: path,
            store_id: id,
            creating,
        }
    }

    #[test]
    fn seal_open_round_trip_and_binding() {
        let cipher = Cipher::new(&StoreKey::from_bytes([1; 32]));
        let aad = Cipher::aad("auth", &2_i32.to_le_bytes());
        let sealed = cipher.seal(&aad, b"secret").unwrap();
        assert_eq!(sealed.len(), 1 + 12 + 6 + 16);
        assert_eq!(cipher.open(&aad, &sealed).unwrap().as_slice(), b"secret");

        // Same plaintext twice gives different ciphertexts (fresh nonce).
        assert_ne!(cipher.seal(&aad, b"secret").unwrap(), sealed);

        // Another record key, another key, or a flipped bit all fail.
        let other = Cipher::aad("auth", &4_i32.to_le_bytes());
        assert!(cipher.open(&other, &sealed).is_none());
        let wrong = Cipher::new(&StoreKey::from_bytes([2; 32]));
        assert!(wrong.open(&aad, &sealed).is_none());
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 0x40;
            assert!(cipher.open(&aad, &bad).is_none(), "byte {i}");
        }
        assert!(cipher.open(&aad, &sealed[..10]).is_none());
        assert!(cipher.open(&aad, &[]).is_none());
    }

    #[test]
    fn parses_key_forms() {
        let raw = [0xab_u8; 32];
        assert_eq!(StoreKey::parse(&raw).unwrap().as_bytes(), &raw);
        let hex = "ab".repeat(32);
        assert_eq!(StoreKey::parse(hex.as_bytes()).unwrap().as_bytes(), &raw);
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        assert_eq!(
            StoreKey::parse(format!("{b64}\n").as_bytes())
                .unwrap()
                .as_bytes(),
            &raw
        );
        assert!(StoreKey::parse(b"short").is_none());
        assert_eq!(format!("{:?}", StoreKey::from_bytes(raw)), "StoreKey(***)");
    }

    #[test]
    fn key_file_create_then_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.key");
        let id = [0; 16];
        let provider = KeyFile::new(&path);
        // Missing file for an existing store is an error, not a silent new key.
        assert!(matches!(
            provider.load(&ctx(&path, &id, false)),
            Err(KeyError::Io { .. })
        ));
        let created = provider.load(&ctx(&path, &id, true)).unwrap().unwrap();
        let loaded = provider.load(&ctx(&path, &id, false)).unwrap().unwrap();
        assert_eq!(created.as_bytes(), loaded.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(
                provider.load(&ctx(&path, &id, false)),
                Err(KeyError::Permissions { .. })
            ));
        }
    }

    #[test]
    fn chain_from_env() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        let id = [0; 16];
        let empty = KeyChain::from_env_with(|_| None);
        assert!(empty.load(&ctx(&path, &id, true)).unwrap().is_none());

        let key_path = path.to_string_lossy().into_owned();
        let chain =
            KeyChain::from_env_with(|name| (name == KEY_FILE_ENV).then(|| key_path.clone()));
        assert!(chain.load(&ctx(&path, &id, true)).unwrap().is_some());

        let pass = KeyChain::from_env_with(|name| (name == PASSPHRASE_ENV).then(|| "x".into()));
        let derived = pass.load(&ctx(&path, &id, false)).unwrap().unwrap();
        let direct = Passphrase::new("x").load(&ctx(&path, &id, false)).unwrap();
        assert_eq!(derived.as_bytes(), direct.unwrap().as_bytes());

        let blank = KeyChain::from_env_with(|name| (name == PASSPHRASE_ENV).then(|| " ".into()));
        assert!(blank.load(&ctx(&path, &id, false)).unwrap().is_none());

        // With both set, the key file wins.
        let both = KeyChain::from_env_with(|name| match name {
            KEY_FILE_ENV => Some(key_path.clone()),
            PASSPHRASE_ENV => Some("x".into()),
            _ => None,
        });
        let file = KeyFile::new(&path).load(&ctx(&path, &id, false)).unwrap();
        let chosen = both.load(&ctx(&path, &id, false)).unwrap().unwrap();
        assert_eq!(chosen.as_bytes(), file.unwrap().as_bytes());
    }

    #[test]
    fn passphrase_derivation_is_pinned() {
        // Expected value from `openssl kdf ... ARGON2ID`; a change here locks users out of
        // their stores.
        let id: [u8; 16] = *b"0123456789abcdef";
        let provider = Passphrase::new("correct horse battery staple");
        let derive = |id: &[u8; 16]| {
            let key = provider.load(&ctx(Path::new("s"), id, false));
            hex::encode(key.unwrap().unwrap().as_bytes())
        };
        assert_eq!(
            derive(&id),
            "efb51f9a76584f6dd6a4f7942a1a2f6ae5a6e4ec5142ff674dfd5d27eb45e446"
        );
        // Another store id gives another key.
        assert_ne!(derive(&[0; 16]), derive(&id));
        assert_eq!(format!("{provider:?}"), "Passphrase(***)");
    }
}
