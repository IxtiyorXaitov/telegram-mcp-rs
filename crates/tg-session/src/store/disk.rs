//! The redb persistence layer: file layout, open/migrate/load, and batch writes.
//!
//! Tables (all keyed and valued by bytes):
//!
//! | table        | key                         | value                         | class    |
//! |--------------|-----------------------------|-------------------------------|----------|
//! | `meta`       | name                        | schema version, store id, ... | critical |
//! | `session`    | field name                  | versioned record (some sealed)| critical |
//! | `auth`       | dc id (i32 LE)              | sealed DC record              | critical |
//! | `channels`   | bare channel id (i64 LE)    | pts                           | critical |
//! | `peers`      | marked id (i64 LE)          | peer record                   | cache    |
//! | `sent_files` | md5 ‖ size ‖ kind           | id, hash, date                | cache    |
//!
//! A damaged record in a critical table stops the open with a clear error; a damaged cache
//! table is cleared and refilled from the server later.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use redb::{
    Builder, Database, DatabaseError, Durability, ReadableDatabase, ReadableTable, StorageError,
    TableDefinition, TableError, WriteTransaction,
};
use zeroize::Zeroizing;

use crate::codec;
use crate::crypto::{Cipher, KeyContext, KeyProvider};
use crate::error::{CodecError, KeyError, StoreError};
use crate::model::SentFileKey;
use crate::store::state::{Put, SessionField, Tables};

type Def = TableDefinition<'static, &'static [u8], &'static [u8]>;

const META: Def = TableDefinition::new("meta");
const SESSION: Def = TableDefinition::new("session");
const AUTH: Def = TableDefinition::new("auth");
const CHANNELS: Def = TableDefinition::new("channels");
const PEERS: Def = TableDefinition::new("peers");
const FILES: Def = TableDefinition::new("sent_files");

const META_SCHEMA: &[u8] = b"schema_version";
const META_STORE_ID: &[u8] = b"store_id";
const META_KEY_CHECK: &[u8] = b"key_check";
const META_CREATED: &[u8] = b"created_at";
const META_FLUSHED: &[u8] = b"flushed_at";
const KEY_CHECK_PLAINTEXT: &[u8] = b"tg-session key check";

/// Current schema version of the store file.
pub const SCHEMA_VERSION: u32 = 1;

/// A forward migration from schema `from` to `from + 1`, run inside one write transaction.
pub(crate) type MigrationFn = fn(&WriteTransaction) -> Result<(), redb::Error>;

/// One step of the migration chain.
#[derive(Clone, Copy)]
pub(crate) struct Migration {
    pub(crate) from: u32,
    pub(crate) run: MigrationFn,
}

/// The migration chain. Empty until the first layout change after version 1.
pub(crate) const MIGRATIONS: &[Migration] = &[];

/// Table identifiers used by write batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableId {
    Session,
    Auth,
    Channels,
    Peers,
    Files,
}

impl TableId {
    fn def(self) -> Def {
        match self {
            Self::Session => SESSION,
            Self::Auth => AUTH,
            Self::Channels => CHANNELS,
            Self::Peers => PEERS,
            Self::Files => FILES,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Auth => "auth",
            Self::Channels => "channels",
            Self::Peers => "peers",
            Self::Files => "sent_files",
        }
    }
}

/// What [`open_blocking`] needs.
pub(crate) struct OpenParams {
    pub(crate) path: PathBuf,
    pub(crate) account: String,
    pub(crate) key: Arc<dyn KeyProvider>,
    pub(crate) peer_capacity: usize,
    pub(crate) file_capacity: usize,
}

/// An opened store: the database, the cipher for sealed records, and the loaded state.
pub(crate) struct Opened {
    pub(crate) db: Database,
    pub(crate) cipher: Cipher,
    pub(crate) state: Tables,
}

pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn map_open_err(path: &Path, err: DatabaseError) -> StoreError {
    match err {
        DatabaseError::DatabaseAlreadyOpen => StoreError::Locked(path.to_path_buf()),
        DatabaseError::Storage(StorageError::Corrupted(detail)) => StoreError::Corrupt {
            path: path.to_path_buf(),
            detail,
        },
        other => StoreError::db(path, other),
    }
}

fn open_db(path: &Path) -> Result<Database, StoreError> {
    let mut builder = Builder::new();
    builder.set_check_integrity_on_open(true);
    builder.create(path).map_err(|e| map_open_err(path, e))
}

/// Creates the store file with owner-only permissions if it does not exist yet.
fn create_private_file(path: &Path) -> Result<(), StoreError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| StoreError::io(parent, e))?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    match opts.open(path) {
        Ok(file) => {
            tg_perms::restrict_or_warn(path);
            file.sync_all().map_err(|e| StoreError::io(path, e))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(StoreError::io(path, e)),
    }
}

/// Path of the copy taken before migrating away from `version`.
pub(crate) fn backup_path(path: &Path, version: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".bak-{version}"));
    PathBuf::from(name)
}

fn backup(path: &Path, version: u32) -> Result<(), StoreError> {
    let dest = backup_path(path, version);
    if dest.exists() {
        // An earlier attempt already saved this version; keep that copy.
        return Ok(());
    }
    std::fs::copy(path, &dest).map_err(|e| StoreError::io(&dest, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| StoreError::io(&dest, e))?;
    }
    tg_perms::restrict_or_warn(&dest);
    // Windows flushes a file only through a handle that may write to it.
    OpenOptions::new()
        .write(true)
        .open(&dest)
        .and_then(|f| f.sync_all())
        .map_err(|e| StoreError::io(&dest, e))
}

fn read_meta(db: &Database, path: &Path, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
    let txn = db.begin_read().map_err(|e| StoreError::db(path, e))?;
    let table = match txn.open_table(META) {
        Ok(t) => t,
        Err(TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(StoreError::db(path, e)),
    };
    let value = table.get(key).map_err(|e| StoreError::db(path, e))?;
    Ok(value.map(|v| v.value().to_vec()))
}

fn read_version(db: &Database, path: &Path) -> Result<Option<u32>, StoreError> {
    let Some(raw) = read_meta(db, path, META_SCHEMA)? else {
        return Ok(None);
    };
    let bytes = <[u8; 4]>::try_from(raw.as_slice()).map_err(|_| StoreError::Corrupt {
        path: path.to_path_buf(),
        detail: "schema version record is malformed".into(),
    })?;
    Ok(Some(u32::from_le_bytes(bytes)))
}

fn immediate_txn(db: &Database, path: &Path) -> Result<WriteTransaction, StoreError> {
    let mut txn = db.begin_write().map_err(|e| StoreError::db(path, e))?;
    txn.set_durability(Durability::Immediate)
        .map_err(|e| StoreError::db(path, e))?;
    txn.set_two_phase_commit(true);
    Ok(txn)
}

fn run_migrations(
    db: &Database,
    path: &Path,
    from: u32,
    target: u32,
    migrations: &[Migration],
) -> Result<(), StoreError> {
    let txn = immediate_txn(db, path)?;
    let mut version = from;
    while version < target {
        let step = migrations
            .iter()
            .find(|m| m.from == version)
            .ok_or_else(|| StoreError::Corrupt {
                path: path.to_path_buf(),
                detail: format!("no migration from schema version {version}"),
            })?;
        (step.run)(&txn).map_err(|e| StoreError::db(path, e))?;
        version = version.saturating_add(1);
        tracing::info!(
            from = step.from,
            to = version,
            "migrated session store schema"
        );
    }
    {
        let mut meta = txn.open_table(META).map_err(|e| StoreError::db(path, e))?;
        meta.insert(META_SCHEMA, target.to_le_bytes().as_slice())
            .map_err(|e| StoreError::db(path, e))?;
    }
    txn.commit().map_err(|e| StoreError::db(path, e))
}

fn init(
    db: &Database,
    path: &Path,
    cipher: &Cipher,
    store_id: &[u8; 16],
    version: u32,
) -> Result<(), StoreError> {
    let check = cipher.seal(&Cipher::aad("meta", META_KEY_CHECK), KEY_CHECK_PLAINTEXT)?;
    let txn = immediate_txn(db, path)?;
    for def in [SESSION, AUTH, CHANNELS, PEERS, FILES] {
        txn.open_table(def).map_err(|e| StoreError::db(path, e))?;
    }
    {
        let mut meta = txn.open_table(META).map_err(|e| StoreError::db(path, e))?;
        let created = now_unix().to_le_bytes();
        let version = version.to_le_bytes();
        for (k, v) in [
            (META_SCHEMA, version.as_slice()),
            (META_STORE_ID, store_id.as_slice()),
            (META_KEY_CHECK, check.as_slice()),
            (META_CREATED, created.as_slice()),
        ] {
            meta.insert(k, v).map_err(|e| StoreError::db(path, e))?;
        }
    }
    txn.commit().map_err(|e| StoreError::db(path, e))
}

/// Opens (creating if needed), migrates, unlocks and loads a store. Blocking.
pub(crate) fn open_blocking(
    params: &OpenParams,
    migrations: &[Migration],
    target: u32,
) -> Result<Opened, StoreError> {
    let path = params.path.as_path();
    create_private_file(path)?;
    let mut db = open_db(path)?;
    let version = read_version(&db, path)?;
    if let Some(found) = version {
        if found > target {
            return Err(StoreError::SchemaTooNew {
                path: path.to_path_buf(),
                found,
                supported: target,
            });
        }
        if found < target {
            drop(db);
            backup(path, found)?;
            db = open_db(path)?;
            run_migrations(&db, path, found, target, migrations)?;
        }
    }

    let creating = version.is_none();
    let store_id: [u8; 16] = if creating {
        let mut id = [0_u8; 16];
        getrandom::fill(&mut id).map_err(|_| KeyError::Rng)?;
        id
    } else {
        read_meta(&db, path, META_STORE_ID)?
            .and_then(|raw| <[u8; 16]>::try_from(raw.as_slice()).ok())
            .ok_or_else(|| StoreError::Corrupt {
                path: path.to_path_buf(),
                detail: "store id is missing".into(),
            })?
    };
    let ctx = KeyContext {
        account: &params.account,
        store_path: path,
        store_id: &store_id,
        creating,
    };
    let key = params.key.load(&ctx)?.ok_or(KeyError::Missing)?;
    let cipher = Cipher::new(&key);
    drop(key);

    if creating {
        init(&db, path, &cipher, &store_id, target)?;
    } else {
        let check = read_meta(&db, path, META_KEY_CHECK)?.ok_or_else(|| StoreError::Corrupt {
            path: path.to_path_buf(),
            detail: "key check record is missing".into(),
        })?;
        let opened = cipher.open(&Cipher::aad("meta", META_KEY_CHECK), &check);
        if opened.as_deref().map(Vec::as_slice) != Some(KEY_CHECK_PLAINTEXT) {
            return Err(StoreError::WrongKey(path.to_path_buf()));
        }
    }

    let mut state = Tables::new(params.peer_capacity, params.file_capacity, false);
    let damaged = load(&db, path, &cipher, &mut state)?;
    for table in damaged {
        tracing::warn!(table = table.name(), "cache table is damaged; clearing it");
        let txn = immediate_txn(&db, path)?;
        txn.delete_table(table.def())
            .map_err(|e| StoreError::db(path, e))?;
        txn.open_table(table.def())
            .map_err(|e| StoreError::db(path, e))?;
        txn.commit().map_err(|e| StoreError::db(path, e))?;
    }
    Ok(Opened { db, cipher, state })
}

fn bad_record(path: &Path, table: &'static str, key: String, source: CodecError) -> StoreError {
    StoreError::BadRecord {
        path: path.to_path_buf(),
        table,
        key,
        source,
    }
}

fn tampered(path: &Path, table: &'static str, key: String) -> StoreError {
    StoreError::Tampered {
        path: path.to_path_buf(),
        table,
        key,
    }
}

fn i32_key(raw: &[u8]) -> Result<i32, CodecError> {
    <[u8; 4]>::try_from(raw)
        .map(i32::from_le_bytes)
        .map_err(|_| CodecError::KeyMismatch)
}

fn i64_key(raw: &[u8]) -> Result<i64, CodecError> {
    <[u8; 8]>::try_from(raw)
        .map(i64::from_le_bytes)
        .map_err(|_| CodecError::KeyMismatch)
}

/// Iterates a table, calling `f` with each key and value. A missing table is empty.
fn scan(
    txn: &redb::ReadTransaction,
    path: &Path,
    def: Def,
    mut f: impl FnMut(&[u8], &[u8]) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let table = match txn.open_table(def) {
        Ok(t) => t,
        Err(TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(e) => return Err(StoreError::db(path, e)),
    };
    for item in table.iter().map_err(|e| StoreError::db(path, e))? {
        let (k, v) = item.map_err(|e| StoreError::db(path, e))?;
        f(k.value(), v.value())?;
    }
    Ok(())
}

/// Loads every table into `state`. Returns the cache tables that held undecodable records.
fn load(
    db: &Database,
    path: &Path,
    cipher: &Cipher,
    state: &mut Tables,
) -> Result<Vec<TableId>, StoreError> {
    let txn = db.begin_read().map_err(|e| StoreError::db(path, e))?;

    scan(&txn, path, SESSION, |k, v| {
        let Some(field) = SessionField::from_key(k) else {
            return Ok(());
        };
        let name = String::from_utf8_lossy(k).into_owned();
        let plain = if field.sealed() {
            cipher
                .open(&Cipher::aad("session", k), v)
                .ok_or_else(|| tampered(path, "session", name.clone()))?
        } else {
            Zeroizing::new(v.to_vec())
        };
        let bad = |e| bad_record(path, "session", name.clone(), e);
        match field {
            SessionField::HomeDc => state.home_dc = Some(codec::decode_i32(&plain).map_err(bad)?),
            SessionField::SelfUser => {
                state.self_user = Some(codec::decode_self(&plain).map_err(bad)?);
            }
            SessionField::UpdateState => {
                state.update_state = Some(codec::decode_update_state(&plain).map_err(bad)?);
            }
            SessionField::DcOptions => {
                state.dc_options = codec::decode_dc_options(&plain).map_err(bad)?;
            }
            SessionField::TakeoutId => {
                state.takeout_id = Some(codec::decode_i64(&plain).map_err(bad)?);
            }
            SessionField::LoginToken => {
                state.login_token = Some(codec::decode_login_token(&plain).map_err(bad)?);
            }
        }
        Ok(())
    })?;

    scan(&txn, path, AUTH, |k, v| {
        let dc_id = i32_key(k).map_err(|e| bad_record(path, "auth", format!("{k:02x?}"), e))?;
        let name = format!("dc {dc_id}");
        let plain = cipher
            .open(&Cipher::aad("auth", k), v)
            .ok_or_else(|| tampered(path, "auth", name.clone()))?;
        let dc = codec::decode_dc(&plain).map_err(|e| bad_record(path, "auth", name.clone(), e))?;
        if dc.dc_id != dc_id {
            return Err(bad_record(path, "auth", name, CodecError::KeyMismatch));
        }
        state.dcs.insert(dc_id, dc);
        Ok(())
    })?;

    scan(&txn, path, CHANNELS, |k, v| {
        let id = i64_key(k).map_err(|e| bad_record(path, "channels", format!("{k:02x?}"), e))?;
        let pts =
            codec::decode_i32(v).map_err(|e| bad_record(path, "channels", id.to_string(), e))?;
        state.channels.insert(id, pts);
        Ok(())
    })?;

    let mut damaged = Vec::new();

    let mut peers = Vec::new();
    let mut peers_ok = true;
    scan(&txn, path, PEERS, |k, v| {
        if !peers_ok {
            return Ok(());
        }
        match (i64_key(k), codec::decode_peer(v)) {
            (Ok(marked), Ok(entry)) if entry.marked_id() == marked => peers.push(entry),
            _ => peers_ok = false,
        }
        Ok(())
    })?;
    if peers_ok {
        // Oldest first, so recency order and username ownership follow write order.
        peers.sort_by_key(|e| (e.date, e.marked_id()));
        for entry in peers {
            state.upsert_peer_loaded(entry);
        }
    } else {
        damaged.push(TableId::Peers);
    }

    let mut files: Vec<(SentFileKey, crate::model::SentFile, i64)> = Vec::new();
    let mut files_ok = true;
    scan(&txn, path, FILES, |k, v| {
        if !files_ok {
            return Ok(());
        }
        match (codec::parse_sent_file_key(k), codec::decode_sent_file(v)) {
            (Ok(key), Ok((file, date))) => files.push((key, file, date)),
            _ => files_ok = false,
        }
        Ok(())
    })?;
    if files_ok {
        files.sort_by_key(|f| f.2);
        for (key, file, date) in files {
            state.files.insert(key, (file, date));
        }
    } else {
        damaged.push(TableId::Files);
    }

    Ok(damaged)
}

/// Writes one batch in a single transaction.
pub(crate) fn write_batch(
    db: &Database,
    path: &Path,
    cipher: &Cipher,
    puts: &[Put],
    durable: bool,
) -> Result<(), StoreError> {
    let mut txn = db.begin_write().map_err(|e| StoreError::db(path, e))?;
    if durable {
        txn.set_durability(Durability::Immediate)
            .map_err(|e| StoreError::db(path, e))?;
        txn.set_two_phase_commit(true);
    } else {
        txn.set_durability(Durability::None)
            .map_err(|e| StoreError::db(path, e))?;
    }
    for group in puts.chunk_by(|a, b| a.table == b.table) {
        let Some(first) = group.first() else {
            continue;
        };
        let table_id = first.table;
        let mut table = txn
            .open_table(table_id.def())
            .map_err(|e| StoreError::db(path, e))?;
        for put in group {
            match &put.value {
                Some(value) if put.sealed => {
                    let sealed =
                        cipher.seal(&Cipher::aad(table_id.name(), &put.key), value.as_slice())?;
                    table
                        .insert(put.key.as_slice(), sealed.as_slice())
                        .map_err(|e| StoreError::db(path, e))?;
                }
                Some(value) => {
                    table
                        .insert(put.key.as_slice(), value.as_slice())
                        .map_err(|e| StoreError::db(path, e))?;
                }
                None => {
                    table
                        .remove(put.key.as_slice())
                        .map_err(|e| StoreError::db(path, e))?;
                }
            }
        }
    }
    if puts.is_empty() {
        // A durable commit with nothing new still has to persist earlier non-durable ones.
        let mut meta = txn.open_table(META).map_err(|e| StoreError::db(path, e))?;
        meta.insert(META_FLUSHED, now_unix().to_le_bytes().as_slice())
            .map_err(|e| StoreError::db(path, e))?;
    }
    txn.commit().map_err(|e| StoreError::db(path, e))
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Raw access to the file for tests that tamper with it.

    use super::{AUTH, Def, META, META_SCHEMA, PEERS, SESSION};

    pub(crate) const AUTH_TABLE: Def = AUTH;
    pub(crate) const SESSION_TABLE: Def = SESSION;
    pub(crate) const PEERS_TABLE: Def = PEERS;
    pub(crate) const META_TABLE: Def = META;
    pub(crate) const SCHEMA_KEY: &[u8] = META_SCHEMA;
}
