//! Read-only importer for SQLite `.session` files (schema version 8 and older).
//!
//! The file is opened with `SQLITE_OPEN_READ_ONLY` and is never modified: no upgrade, no
//! journal-mode change, no username clean-up. Older files are read as they would look after a
//! schema upgrade: entities are dropped below version 5 (hashes written by those versions may
//! be wrong) and sent files below version 3.
//!
//! Columns are read by name and accept the type variations SQLite affinity produces:
//! `entities.phone` may be INTEGER or TEXT, `update_state.date` INTEGER or REAL.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row};
use tg_crypto::AuthKey;

use crate::error::ImportError;
use crate::model::{
    DcAuth, PeerEntry, SelfUser, SentFile, SentFileKey, SentFileKind, SessionData, UpdateState,
};
use crate::peer::{PeerKind, resolve_id};
use crate::string_session::StringSession;

/// The newest known schema version.
pub(crate) const CURRENT_VERSION: i64 = 8;

/// Session file name rule: append `.session` unless the name already ends with it.
#[must_use]
pub fn session_file_path(name: &str) -> PathBuf {
    if name.ends_with(".session") {
        PathBuf::from(name)
    } else {
        PathBuf::from(format!("{name}.session"))
    }
}

/// One row of the `entities` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityRow {
    /// Marked peer id; `0` is the row that stores the self user id.
    pub id: i64,
    /// Access hash (`0` for basic chats, the self user id for row `0`).
    pub hash: i64,
    /// Lowercased username.
    pub username: Option<String>,
    /// Phone number as text.
    pub phone: Option<String>,
    /// Display name.
    pub name: Option<String>,
    /// Unix time of the last write.
    pub date: Option<i64>,
}

/// One row of the `sent_files` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentFileRow {
    /// MD5 digest.
    pub md5: Vec<u8>,
    /// File size.
    pub size: i64,
    /// `0` document, `1` photo.
    pub kind: i64,
    /// Media id.
    pub id: i64,
    /// Access hash.
    pub hash: i64,
}

/// One row of the `update_state` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateStateRow {
    /// `0` for the account state, otherwise a bare channel id.
    pub id: i64,
    /// pts.
    pub pts: i64,
    /// qts.
    pub qts: i64,
    /// Unix time, rounded down when stored as REAL.
    pub date: i64,
    /// seq.
    pub seq: i64,
}

/// Everything read from a `.session` file.
#[derive(Debug, Clone)]
pub struct SqliteSessionFile {
    /// Value of the `version` table.
    pub version: i64,
    /// Home DC id (`0` for a fresh session).
    pub dc_id: i32,
    /// DC address as stored.
    pub server_address: Option<String>,
    /// DC port.
    pub port: Option<u16>,
    /// Permanent auth key, if present.
    pub auth_key: Option<AuthKey>,
    /// Takeout session id.
    pub takeout_id: Option<i64>,
    /// Temporary auth key, if one was stored.
    pub tmp_auth_key: Option<AuthKey>,
    /// Entity rows in id order.
    pub entities: Vec<EntityRow>,
    /// Sent-file rows.
    pub sent_files: Vec<SentFileRow>,
    /// Update state rows in id order.
    pub update_states: Vec<UpdateStateRow>,
}

struct Ctx<'a> {
    path: &'a Path,
}

impl Ctx<'_> {
    fn sql(&self, source: rusqlite::Error) -> ImportError {
        ImportError::Sqlite {
            path: self.path.to_path_buf(),
            source,
        }
    }

    fn bad(&self, table: &'static str, column: &'static str) -> ImportError {
        ImportError::BadValue {
            path: self.path.to_path_buf(),
            table,
            column,
        }
    }
}

/// Column values of one row, looked up by name.
struct Columns<'r, 's> {
    row: &'r Row<'s>,
    names: &'r HashMap<String, usize>,
}

impl Columns<'_, '_> {
    fn get(&self, name: &str) -> Option<ValueRef<'_>> {
        let idx = *self.names.get(name)?;
        self.row.get_ref(idx).ok()
    }

    fn int(&self, name: &str) -> Option<i64> {
        match self.get(name)? {
            ValueRef::Integer(v) => Some(v),
            ValueRef::Real(v) => real_to_int(v),
            _ => None,
        }
    }

    fn text(&self, name: &str) -> Option<String> {
        match self.get(name)? {
            ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
            ValueRef::Integer(v) => Some(v.to_string()),
            _ => None,
        }
    }

    fn blob(&self, name: &str) -> Option<Vec<u8>> {
        match self.get(name)? {
            ValueRef::Blob(b) | ValueRef::Text(b) => Some(b.to_vec()),
            _ => None,
        }
    }
}

/// Rounds a REAL down to an integer; `None` for NaN or out-of-range values.
fn real_to_int(v: f64) -> Option<i64> {
    let floored = v.floor();
    // i64::MAX is not exactly representable; 2^63 is the first value out of range.
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&floored) {
        #[allow(clippy::cast_possible_truncation)]
        Some(floored as i64)
    } else {
        None
    }
}

fn table_exists(conn: &Connection, ctx: &Ctx<'_>, name: &str) -> Result<bool, ImportError> {
    conn.query_row(
        "select count(*) from sqlite_master where type = 'table' and name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(|e| ctx.sql(e))
}

fn for_each_row(
    conn: &Connection,
    ctx: &Ctx<'_>,
    sql: &str,
    mut f: impl FnMut(&Columns<'_, '_>) -> Result<(), ImportError>,
) -> Result<(), ImportError> {
    let mut stmt = conn.prepare(sql).map_err(|e| ctx.sql(e))?;
    let names: HashMap<String, usize> = stmt
        .column_names()
        .enumerate()
        .map(|(i, n)| (n.to_ascii_lowercase(), i))
        .collect();
    let mut rows = stmt.query([]).map_err(|e| ctx.sql(e))?;
    while let Some(row) = rows.next().map_err(|e| ctx.sql(e))? {
        f(&Columns { row, names: &names })?;
    }
    Ok(())
}

fn auth_key(raw: Option<Vec<u8>>) -> Result<Option<AuthKey>, ()> {
    match raw {
        None => Ok(None),
        Some(bytes) if bytes.is_empty() => Ok(None),
        Some(bytes) => AuthKey::from_slice(&bytes).map(Some).map_err(|_| ()),
    }
}

impl SqliteSessionFile {
    /// Reads a `.session` file without modifying it.
    ///
    /// Blocking: call it from `spawn_blocking` inside async code.
    ///
    /// # Errors
    /// [`ImportError`] if the file is missing, is not a session file, or holds values that
    /// cannot be interpreted (for example an auth key that is not 256 bytes).
    pub fn read(path: &Path) -> Result<Self, ImportError> {
        if !path.is_file() {
            return Err(ImportError::NotFound(path.to_path_buf()));
        }
        let ctx = Ctx { path };
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| ctx.sql(e))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| ctx.sql(e))?;

        if !table_exists(&conn, &ctx, "version")? {
            return Err(ImportError::NotSessionFile(path.to_path_buf()));
        }
        let version: i64 = conn
            .query_row("select version from version", [], |row| row.get(0))
            .map_err(|e| ctx.sql(e))?;
        if version > CURRENT_VERSION {
            tracing::warn!(
                version,
                "session file is newer than schema {CURRENT_VERSION}; reading known columns only"
            );
        }

        let mut out = Self {
            version,
            dc_id: 0,
            server_address: None,
            port: None,
            auth_key: None,
            takeout_id: None,
            tmp_auth_key: None,
            entities: Vec::new(),
            sent_files: Vec::new(),
            update_states: Vec::new(),
        };

        let mut seen_session = false;
        for_each_row(&conn, &ctx, "select * from sessions", |c| {
            if seen_session {
                return Ok(());
            }
            seen_session = true;
            out.dc_id = match c.int("dc_id") {
                Some(v) => i32::try_from(v).map_err(|_| ctx.bad("sessions", "dc_id"))?,
                None => 0,
            };
            out.server_address = c.text("server_address");
            out.port = match c.int("port") {
                Some(v) => Some(u16::try_from(v).map_err(|_| ctx.bad("sessions", "port"))?),
                None => None,
            };
            out.auth_key =
                auth_key(c.blob("auth_key")).map_err(|()| ctx.bad("sessions", "auth_key"))?;
            out.takeout_id = c.int("takeout_id");
            // A malformed temporary key is not worth failing the import for.
            out.tmp_auth_key = auth_key(c.blob("tmp_auth_key")).ok().flatten();
            Ok(())
        })?;

        // The upgrade from version 4 deletes every entity.
        if version >= 5 && table_exists(&conn, &ctx, "entities")? {
            for_each_row(&conn, &ctx, "select * from entities order by id", |c| {
                let id = c.int("id").ok_or_else(|| ctx.bad("entities", "id"))?;
                let hash = c.int("hash").ok_or_else(|| ctx.bad("entities", "hash"))?;
                out.entities.push(EntityRow {
                    id,
                    hash,
                    username: c.text("username"),
                    phone: c.text("phone"),
                    name: c.text("name"),
                    date: c.int("date"),
                });
                Ok(())
            })?;
        }

        // The upgrade from version 2 recreates the sent_files table empty.
        if version >= 3 && table_exists(&conn, &ctx, "sent_files")? {
            for_each_row(&conn, &ctx, "select * from sent_files", |c| {
                let (Some(md5), Some(size), Some(kind), Some(id), Some(hash)) = (
                    c.blob("md5_digest"),
                    c.int("file_size"),
                    c.int("type"),
                    c.int("id"),
                    c.int("hash"),
                ) else {
                    return Ok(());
                };
                out.sent_files.push(SentFileRow {
                    md5,
                    size,
                    kind,
                    id,
                    hash,
                });
                Ok(())
            })?;
        }

        if table_exists(&conn, &ctx, "update_state")? {
            for_each_row(&conn, &ctx, "select * from update_state order by id", |c| {
                let id = c.int("id").ok_or_else(|| ctx.bad("update_state", "id"))?;
                out.update_states.push(UpdateStateRow {
                    id,
                    pts: c.int("pts").unwrap_or(0),
                    qts: c.int("qts").unwrap_or(0),
                    date: c.int("date").unwrap_or(0),
                    seq: c.int("seq").unwrap_or(0),
                });
                Ok(())
            })?;
        }

        Ok(out)
    }

    /// Converts to the store's data model.
    ///
    /// Reading rules: row `0` of `entities` carries the self user id in its
    /// hash column; when several rows share a username, only the most recently written one
    /// keeps it; `update_state` row `0` is the account state, other rows are channel pts.
    ///
    /// # Errors
    /// [`ImportError::BadValue`] if the stored server address is not an IP address.
    pub fn to_session_data(&self, path: &Path) -> Result<SessionData, ImportError> {
        let bad = |table, column| ImportError::BadValue {
            path: path.to_path_buf(),
            table,
            column,
        };
        let mut data = SessionData::default();
        if self.dc_id != 0 {
            data.home_dc = Some(self.dc_id);
            if let (Some(addr), Some(port)) = (&self.server_address, self.port) {
                let addr: IpAddr = addr
                    .trim()
                    .parse()
                    .map_err(|_| bad("sessions", "server_address"))?;
                let mut dc = DcAuth::new(self.dc_id, addr, port);
                dc.auth_key.clone_from(&self.auth_key);
                data.dcs.push(dc);
            }
        }
        data.takeout_id = self.takeout_id;

        let clamp = |v: i64| i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX });
        for row in &self.update_states {
            if row.id == 0 {
                data.update_state = Some(UpdateState {
                    pts: clamp(row.pts),
                    qts: clamp(row.qts),
                    date: clamp(row.date),
                    seq: clamp(row.seq),
                });
            } else {
                data.channel_pts.push((row.id, clamp(row.pts)));
            }
        }

        // Newest row per username keeps it; on equal dates the later row wins.
        let mut username_owner: HashMap<&str, (i64, usize)> = HashMap::new();
        for (idx, row) in self.entities.iter().enumerate() {
            if let Some(username) = row.username.as_deref() {
                let written = row.date.unwrap_or(0);
                let replace = username_owner
                    .get(username)
                    .is_none_or(|&(best, _)| written >= best);
                if replace {
                    username_owner.insert(username, (written, idx));
                }
            }
        }

        for (idx, row) in self.entities.iter().enumerate() {
            if row.id == 0 {
                data.self_user = Some(SelfUser {
                    id: row.hash,
                    bot: false,
                });
                continue;
            }
            let (bare, kind) = resolve_id(row.id);
            let mut entry = PeerEntry {
                kind,
                id: bare,
                access_hash: (kind != PeerKind::Chat).then_some(row.hash),
                min: false,
                usernames: Vec::new(),
                phone: row.phone.clone(),
                name: row.name.clone(),
                date: row.date.unwrap_or(0),
            };
            if let Some(username) = row.username.as_deref()
                && username_owner.get(username).is_some_and(|&(_, i)| i == idx)
            {
                entry.usernames.push(username.to_lowercase());
            }
            data.peers.push(entry);
        }

        for row in &self.sent_files {
            let (Ok(md5), Some(kind)) = (
                <[u8; 16]>::try_from(row.md5.as_slice()),
                SentFileKind::from_legacy(row.kind),
            ) else {
                continue;
            };
            data.sent_files.push((
                SentFileKey {
                    md5,
                    size: row.size,
                    kind,
                },
                SentFile {
                    id: row.id,
                    access_hash: row.hash,
                },
            ));
        }
        Ok(data)
    }
}

impl From<&StringSession> for SessionData {
    fn from(s: &StringSession) -> Self {
        let dc_id = i32::from(s.dc_id);
        let mut dc = DcAuth::new(dc_id, s.addr, s.port);
        dc.auth_key.clone_from(&s.auth_key);
        Self {
            home_dc: Some(dc_id),
            dcs: vec![dc],
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_rule() {
        assert_eq!(session_file_path("anon"), PathBuf::from("anon.session"));
        assert_eq!(session_file_path("a.session"), PathBuf::from("a.session"));
    }

    #[test]
    fn real_dates_round_down() {
        assert_eq!(real_to_int(1_714_953_600.75), Some(1_714_953_600));
        assert_eq!(real_to_int(-0.5), Some(-1));
        assert_eq!(real_to_int(f64::NAN), None);
        assert_eq!(real_to_int(1e30), None);
    }

    #[test]
    fn missing_and_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.session");
        assert!(matches!(
            SqliteSessionFile::read(&missing),
            Err(ImportError::NotFound(_))
        ));
        let foreign = dir.path().join("other.session");
        let conn = Connection::open(&foreign).unwrap();
        conn.execute_batch("create table x (a integer)").unwrap();
        drop(conn);
        assert!(matches!(
            SqliteSessionFile::read(&foreign),
            Err(ImportError::NotSessionFile(_))
        ));
    }

    #[test]
    fn self_row_text_phone_and_username_ties() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v8.session");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "create table version (version integer primary key);
             insert into version values (8);
             create table sessions (dc_id integer primary key, server_address text,
                                    port integer, auth_key blob, takeout_id integer,
                                    tmp_auth_key blob);
             insert into sessions values (4, '2001:67c:4e8:f004::a', 443, zeroblob(256), 7, x'');
             create table entities (id integer primary key, hash integer not null,
                                    username text, phone integer, name text, date integer);
             insert into entities values (0, 777, null, null, null, 10);
             insert into entities values (777, 5, null, '+44 (text)', 'Me', 10);
             insert into entities values (-1000000000001, 6, 'same', null, 'Chan', 20);
             insert into entities values (9, 7, 'same', null, 'User', 20);",
        )
        .unwrap();
        drop(conn);
        let s = SqliteSessionFile::read(&path).unwrap();
        // An all-zero blob is still 256 bytes, so it is kept as a key.
        assert!(s.auth_key.is_some());
        assert_eq!(s.entities[3].phone.as_deref(), Some("+44 (text)"));
        let data = s.to_session_data(&path).unwrap();
        assert_eq!(
            data.self_user,
            Some(SelfUser {
                id: 777,
                bot: false
            })
        );
        assert_eq!(data.takeout_id, Some(7));
        assert_eq!(data.dcs[0].addr.to_string(), "2001:67c:4e8:f004::a");
        // Equal dates: the later row (higher id, so the user) keeps the username.
        let owner: Vec<i64> = data
            .peers
            .iter()
            .filter(|p| p.usernames.iter().any(|u| u == "same"))
            .map(PeerEntry::marked_id)
            .collect();
        assert_eq!(owner, vec![9]);
    }

    #[test]
    fn old_schema_and_affinity_variants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4.session");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "create table version (version integer primary key);
             insert into version values (4);
             create table sessions (dc_id integer primary key, server_address text,
                                    port integer, auth_key blob, takeout_id integer);
             insert into sessions values (2, '149.154.167.51', 443, x'', null);
             create table entities (id integer primary key, hash integer not null,
                                    username text, phone integer, name text);
             insert into entities values (5, 6, 'gone', null, 'Gone');
             create table update_state (id integer primary key, pts integer, qts integer,
                                        date integer, seq integer);
             insert into update_state values (0, 10, 0, 1714953600.5, 3);
             insert into update_state values (77, 5, 0, 1714953600, 0);",
        )
        .unwrap();
        drop(conn);
        let s = SqliteSessionFile::read(&path).unwrap();
        assert_eq!(s.version, 4);
        assert!(s.auth_key.is_none());
        assert!(s.tmp_auth_key.is_none());
        assert!(
            s.entities.is_empty(),
            "entities are dropped below version 5"
        );
        assert_eq!(s.update_states[0].date, 1_714_953_600);
        let data = s.to_session_data(&path).unwrap();
        assert_eq!(data.home_dc, Some(2));
        assert_eq!(data.update_state.unwrap().pts, 10);
        assert_eq!(data.channel_pts, vec![(77, 5)]);
    }
}
