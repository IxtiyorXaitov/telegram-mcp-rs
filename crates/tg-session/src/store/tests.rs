#![allow(clippy::arithmetic_side_effects)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use redb::{ReadableDatabase as _, ReadableTable as _};
use zeroize::Zeroizing;

use super::disk::test_support::{AUTH_TABLE, META_TABLE, PEERS_TABLE, SCHEMA_KEY, SESSION_TABLE};
use super::disk::{Migration, backup_path};
use super::*;
use crate::crypto::{KeyChain, Passphrase, StaticKey, StoreKey};
use crate::error::KeyError;
use crate::model::{FutureSalt, SentFileKind};
use crate::peer::PeerKind;
use crate::{AuthKey, StoreError};

fn key(byte: u8) -> StaticKey {
    StaticKey(StoreKey::from_bytes([byte; 32]))
}

fn config(path: &Path, key_byte: u8) -> StoreConfig {
    let mut config = StoreConfig::new(path, key(key_byte));
    config.account = "test".into();
    config
}

fn auth_key(byte: u8) -> AuthKey {
    let mut raw = [byte; 256];
    raw[0] = 0x5a;
    AuthKey::from_bytes(raw)
}

fn dc(dc_id: i32, key_byte: u8) -> DcAuth {
    let mut dc = DcAuth::new(dc_id, "149.154.167.51".parse().unwrap(), 443)
        .with_auth_key(auth_key(key_byte));
    dc.time_offset = 7;
    dc.salts = vec![FutureSalt {
        valid_since: 10,
        valid_until: 20,
        salt: 0x1234,
    }];
    dc
}

fn file_key(byte: u8) -> SentFileKey {
    SentFileKey {
        md5: [byte; 16],
        size: 1024,
        kind: SentFileKind::Document,
    }
}

fn store_path(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("acc.redb")
}

/// Reopens a store whose writer may still be closing the file after a drop.
async fn reopen_when_free(config: StoreConfig) -> Store {
    for _ in 0..200 {
        match Store::open(config.clone()).await {
            Ok(store) => return store,
            Err(StoreError::Locked(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
            Err(e) => panic!("reopen failed: {e}"),
        }
    }
    panic!("store stayed locked");
}

async fn fill_critical(store: &Store) {
    store.put_dc(dc(2, 1)).await.unwrap();
    store.put_dc(dc(4, 2)).await.unwrap();
    store.set_home_dc(2).await.unwrap();
    store
        .set_self_user(Some(SelfUser { id: 42, bot: true }))
        .await
        .unwrap();
    store
        .set_update_state(UpdateState {
            pts: 100,
            qts: 5,
            date: 1_700_000_000,
            seq: 9,
        })
        .await
        .unwrap();
    store
        .save_update_states(None, &[(1_987_654_321, 77), (1_111, 3)])
        .await
        .unwrap();
    store.set_takeout_id(Some(99)).await.unwrap();
    store
        .set_login_token(Some(LoginToken {
            dc_id: 2,
            expires: 123,
            token: Zeroizing::new(vec![1, 2, 3]),
        }))
        .await
        .unwrap();
    store
        .set_dc_options(vec![DcOption {
            dc_id: 1,
            addr: "149.154.175.53".parse().unwrap(),
            port: 443,
            flags: 0,
            secret: None,
        }])
        .await
        .unwrap();
}

fn assert_critical(store: &Store) {
    assert_eq!(store.home_dc(), Some(2));
    let dcs = store.dcs();
    assert_eq!(dcs.len(), 2);
    assert_eq!(
        dcs[0].auth_key.as_ref().unwrap().as_bytes(),
        auth_key(1).as_bytes()
    );
    assert_eq!(dcs[0].time_offset, 7);
    assert_eq!(dcs[0].salts.len(), 1);
    assert_eq!(
        dcs[1].auth_key.as_ref().unwrap().as_bytes(),
        auth_key(2).as_bytes()
    );
    assert_eq!(store.self_user(), Some(SelfUser { id: 42, bot: true }));
    assert_eq!(store.update_state().unwrap().pts, 100);
    assert_eq!(
        store.channel_states(),
        vec![(1_111, 3), (1_987_654_321, 77)]
    );
    assert_eq!(store.takeout_id(), Some(99));
    assert_eq!(store.login_token().unwrap().token.as_slice(), &[1, 2, 3]);
    assert_eq!(store.dc_options().len(), 1);
}

#[tokio::test]
async fn memory_store_works_without_disk() {
    let store = Store::memory();
    assert!(!store.is_persistent());
    fill_critical(&store).await;
    assert_critical(&store);
    store.put_peer(PeerEntry::user(5, 50).with_username("Five"));
    assert_eq!(
        store.resolve(PeerKey::Text("@five")),
        Some(InputPeerRef::User {
            user_id: 5,
            access_hash: 50
        })
    );
    store.flush().await.unwrap();
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn round_trip_through_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.put_peers([
        PeerEntry::user(7, -9)
            .with_username("Jane")
            .with_phone("15551234567")
            .with_name("Jane Doe"),
        PeerEntry::chat(4_567_890).with_name("Small group"),
        PeerEntry::channel(1_987_654_321, 11).with_username("chan"),
    ]);
    store.put_sent_file(
        file_key(1),
        SentFile {
            id: 3,
            access_hash: 4,
        },
    );
    store.shutdown().await.unwrap();
    assert!(matches!(
        store.set_home_dc(3).await,
        Err(StoreError::Closed)
    ));

    let store = Store::open(config(&path, 1)).await.unwrap();
    assert_critical(&store);
    assert_eq!(store.peer_count(), 3);
    assert_eq!(store.peer_by_username("@JANE").unwrap().id, 7);
    assert_eq!(store.peer_by_phone("+1 555 123 4567").unwrap().id, 7);
    assert_eq!(
        store.resolve(PeerKey::Id(1_987_654_321)),
        Some(InputPeerRef::Channel {
            channel_id: 1_987_654_321,
            access_hash: 11
        })
    );
    assert_eq!(
        store.resolve(PeerKey::Text("Small group")),
        Some(InputPeerRef::Chat { chat_id: 4_567_890 })
    );
    assert_eq!(
        store.sent_file(&file_key(1)),
        Some(SentFile {
            id: 3,
            access_hash: 4
        })
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn critical_writes_survive_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let mut cfg = config(&path, 1);
    // Keep cache writes pending so the crash happens with unflushed work around.
    cfg.group_commit_delay = Duration::from_secs(3600);
    cfg.durable_flush_interval = Duration::from_secs(3600);
    let store = Store::open(cfg.clone()).await.unwrap();
    store.put_peer(PeerEntry::user(1, 1));
    fill_critical(&store).await;
    store.put_peer(PeerEntry::user(2, 2));
    store.halt().await;
    drop(store);

    let store = Store::open(cfg).await.unwrap();
    assert_critical(&store);
    // The peer written before the critical commit rode along with it.
    assert!(store.peer(PeerKind::User, 1).is_some());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn cache_is_flushed_on_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let mut cfg = config(&path, 1);
    cfg.group_commit_delay = Duration::from_secs(3600);
    cfg.durable_flush_interval = Duration::from_secs(3600);
    let store = Store::open(cfg.clone()).await.unwrap();
    store.put_peer(PeerEntry::user(1, 10));
    store.put_sent_file(
        file_key(2),
        SentFile {
            id: 1,
            access_hash: 2,
        },
    );
    store.shutdown().await.unwrap();

    let store = Store::open(cfg).await.unwrap();
    assert_eq!(store.peer(PeerKind::User, 1).unwrap().access_hash, Some(10));
    assert!(store.sent_file(&file_key(2)).is_some());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn cache_becomes_durable_without_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let mut cfg = config(&path, 1);
    cfg.group_commit_delay = Duration::from_millis(5);
    cfg.durable_flush_interval = Duration::from_millis(20);
    let store = Store::open(cfg.clone()).await.unwrap();
    store.put_peer(PeerEntry::user(1, 10));
    tokio::time::sleep(Duration::from_millis(300)).await;
    store.halt().await;
    drop(store);

    let store = Store::open(cfg).await.unwrap();
    assert!(store.peer(PeerKind::User, 1).is_some());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_commit_triggers_on_record_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let mut cfg = config(&path, 1);
    cfg.group_commit_delay = Duration::from_secs(3600);
    cfg.durable_flush_interval = Duration::from_secs(3600);
    cfg.group_commit_max = 5;
    let store = Store::open(cfg).await.unwrap();
    store.put_peers((1..=4).map(|i| PeerEntry::user(i, i)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(store.shared.state.read().dirty.keys.cache_len(), 4);
    store.put_peer(PeerEntry::user(5, 5));
    let mut cleared = false;
    for _ in 0..100 {
        if store.shared.state.read().dirty.keys.cache_len() == 0 {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        cleared,
        "five dirty records should commit without waiting for the timer"
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn dropping_without_shutdown_still_flushes() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let mut cfg = config(&path, 1);
    cfg.group_commit_delay = Duration::from_secs(3600);
    let store = Store::open(cfg.clone()).await.unwrap();
    fill_critical(&store).await;
    store.put_peer(PeerEntry::user(9, 90));
    drop(store);

    let store = reopen_when_free(cfg).await;
    assert_critical(&store);
    assert!(store.peer(PeerKind::User, 9).is_some());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn second_open_is_rejected_while_locked() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    assert!(matches!(
        Store::open(config(&path, 1)).await,
        Err(StoreError::Locked(_))
    ));
    store.shutdown().await.unwrap();
    Store::open(config(&path, 1))
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn lru_eviction_is_mirrored_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let mut cfg = config(&path, 1);
    cfg.peer_capacity = 3;
    let store = Store::open(cfg.clone()).await.unwrap();
    store.put_peers([
        PeerEntry::user(1, 1),
        PeerEntry::user(2, 2),
        PeerEntry::user(3, 3),
    ]);
    // Touch 1 so that 2 is the least recently used.
    assert!(store.peer(PeerKind::User, 1).is_some());
    store.put_peer(PeerEntry::user(4, 4));
    assert_eq!(store.peer_count(), 3);
    assert!(store.peer(PeerKind::User, 2).is_none());
    store.shutdown().await.unwrap();

    // Reopen with a larger bound: the evicted peer is gone from disk too.
    cfg.peer_capacity = 100;
    let store = Store::open(cfg.clone()).await.unwrap();
    assert_eq!(store.peer_count(), 3);
    assert!(store.peer(PeerKind::User, 2).is_none());
    store.shutdown().await.unwrap();

    // Lowering the bound trims the file on the next open.
    cfg.peer_capacity = 1;
    let store = Store::open(cfg.clone()).await.unwrap();
    assert_eq!(store.peer_count(), 1);
    store.shutdown().await.unwrap();
    cfg.peer_capacity = 100;
    let store = Store::open(cfg).await.unwrap();
    assert_eq!(store.peer_count(), 1);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn self_user_is_never_evicted() {
    let store = Store::memory_with_capacity(2, 2);
    store
        .set_self_user(Some(SelfUser { id: 1, bot: false }))
        .await
        .unwrap();
    store.put_peer(PeerEntry::user(1, 1));
    for i in 2..10 {
        store.put_peer(PeerEntry::user(i, i));
    }
    assert!(store.peer(PeerKind::User, 1).is_some());
    assert_eq!(store.peer_count(), 2);
}

#[tokio::test]
async fn wrong_key_is_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();

    let err = Store::open(config(&path, 2)).await.unwrap_err();
    assert!(matches!(err, StoreError::WrongKey(_)), "{err}");
    assert!(err.to_string().contains("cannot be decrypted"));

    // No key at all is also an error, never a silent fresh start.
    let mut no_key = config(&path, 1);
    no_key.key = Arc::new(KeyChain::new());
    assert!(matches!(
        Store::open(no_key).await,
        Err(StoreError::Key(KeyError::Missing))
    ));

    // The original key still works and nothing was lost.
    let store = Store::open(config(&path, 1)).await.unwrap();
    assert_critical(&store);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn passphrase_unlocks_only_its_own_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let with = |passphrase: &str| StoreConfig::new(&path, Passphrase::new(passphrase));
    let store = Store::open(with("open sesame")).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();

    let err = Store::open(with("open sesame ")).await.unwrap_err();
    assert!(matches!(err, StoreError::WrongKey(_)), "{err}");

    let store = Store::open(with("open sesame")).await.unwrap();
    assert_critical(&store);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn secrets_are_not_stored_in_plain_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    store.put_dc(dc(2, 0xc3)).await.unwrap();
    store.shutdown().await.unwrap();
    let raw = std::fs::read(&path).unwrap();
    let key = auth_key(0xc3);
    let needle = &key.as_bytes()[1..33];
    assert!(!raw.windows(needle.len()).any(|w| w == needle));
}

fn with_raw_db(path: &Path, f: impl FnOnce(&redb::WriteTransaction)) {
    let db = redb::Database::open(path).unwrap();
    let txn = db.begin_write().unwrap();
    f(&txn);
    txn.commit().unwrap();
}

#[tokio::test]
async fn tampered_auth_record_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();

    with_raw_db(&path, |txn| {
        let mut table = txn.open_table(AUTH_TABLE).unwrap();
        let key = 2_i32.to_le_bytes();
        let mut value = table.get(key.as_slice()).unwrap().unwrap().value().to_vec();
        let last = value.len() - 1;
        value[last] ^= 1;
        table.insert(key.as_slice(), value.as_slice()).unwrap();
    });
    let err = Store::open(config(&path, 1)).await.unwrap_err();
    assert!(
        matches!(&err, StoreError::Tampered { table: "auth", key, .. } if key == "dc 2"),
        "{err}"
    );
}

#[tokio::test]
async fn swapped_auth_records_are_detected() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();

    // Each record is bound to its key, so moving DC 4's sealed record under DC 2 fails.
    with_raw_db(&path, |txn| {
        let mut table = txn.open_table(AUTH_TABLE).unwrap();
        let four = table
            .get(4_i32.to_le_bytes().as_slice())
            .unwrap()
            .unwrap()
            .value()
            .to_vec();
        table
            .insert(2_i32.to_le_bytes().as_slice(), four.as_slice())
            .unwrap();
    });
    assert!(matches!(
        Store::open(config(&path, 1)).await,
        Err(StoreError::Tampered { table: "auth", .. })
    ));
}

#[tokio::test]
async fn tampered_login_token_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();

    with_raw_db(&path, |txn| {
        let mut table = txn.open_table(SESSION_TABLE).unwrap();
        let mut value = table
            .get(b"login_token".as_slice())
            .unwrap()
            .unwrap()
            .value()
            .to_vec();
        value[14] ^= 0x80;
        table
            .insert(b"login_token".as_slice(), value.as_slice())
            .unwrap();
    });
    assert!(matches!(
        Store::open(config(&path, 1)).await,
        Err(StoreError::Tampered {
            table: "session",
            ..
        })
    ));
}

#[tokio::test]
async fn damaged_cache_table_is_cleared_but_auth_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.put_peers([PeerEntry::user(1, 1), PeerEntry::user(2, 2)]);
    store.shutdown().await.unwrap();

    with_raw_db(&path, |txn| {
        let mut table = txn.open_table(PEERS_TABLE).unwrap();
        table
            .insert(1_i64.to_le_bytes().as_slice(), [9_u8, 9, 9].as_slice())
            .unwrap();
    });
    let store = Store::open(config(&path, 1)).await.unwrap();
    assert_critical(&store);
    assert_eq!(store.peer_count(), 0);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn corrupt_file_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();

    let mut raw = std::fs::read(&path).unwrap();
    for b in raw.iter_mut().skip(64) {
        *b = 0xa5;
    }
    std::fs::write(&path, &raw).unwrap();
    assert!(Store::open(config(&path, 1)).await.is_err());

    std::fs::write(&path, b"definitely not a database").unwrap();
    assert!(Store::open(config(&path, 1)).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn store_file_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("acc.redb");
    let store = Store::open(config(&path, 1)).await.unwrap();
    store.shutdown().await.unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

fn add_marker(txn: &redb::WriteTransaction) -> Result<(), redb::Error> {
    let mut meta = txn.open_table(META_TABLE)?;
    meta.insert(b"migrated".as_slice(), b"yes".as_slice())?;
    Ok(())
}

static TEST_MIGRATIONS: &[Migration] = &[Migration {
    from: 1,
    run: add_marker,
}];

fn file_schema_version(path: &Path) -> u32 {
    let db = redb::Database::open(path).unwrap();
    let txn = db.begin_read().unwrap();
    let meta = txn.open_table(META_TABLE).unwrap();
    let raw = meta.get(SCHEMA_KEY).unwrap().unwrap().value().to_vec();
    u32::from_le_bytes(raw.try_into().unwrap())
}

#[tokio::test]
async fn migrations_back_up_then_move_forward() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();
    assert_eq!(file_schema_version(&path), SCHEMA_VERSION);

    let target = SCHEMA_VERSION + 1;
    let store = Store::open_with(config(&path, 1), TEST_MIGRATIONS, target)
        .await
        .unwrap();
    assert_critical(&store);
    store.shutdown().await.unwrap();

    assert_eq!(file_schema_version(&path), target);
    let backup = backup_path(&path, SCHEMA_VERSION);
    assert!(backup.ends_with("acc.redb.bak-1"));
    assert_eq!(file_schema_version(&backup), SCHEMA_VERSION);
    {
        let db = redb::Database::open(&path).unwrap();
        let txn = db.begin_read().unwrap();
        let meta = txn.open_table(META_TABLE).unwrap();
        assert!(meta.get(b"migrated".as_slice()).unwrap().is_some());
    }

    // A build that only knows the older schema refuses the migrated file.
    assert!(matches!(
        Store::open(config(&path, 1)).await,
        Err(StoreError::SchemaTooNew { found, supported, .. }) if found == target && supported == SCHEMA_VERSION
    ));

    // The backup is a working copy of the old store.
    let store = Store::open(config(&backup, 1)).await.unwrap();
    assert_critical(&store);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_migration_step_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    Store::open(config(&path, 1))
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
    let err = Store::open_with(config(&path, 1), TEST_MIGRATIONS, SCHEMA_VERSION + 2)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Corrupt { .. }), "{err}");
    // The failed migration ran in one transaction, so the file is still at the old version.
    assert_eq!(file_schema_version(&path), SCHEMA_VERSION);
}

#[tokio::test]
async fn update_dc_and_clear_auth() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let store = Store::open(config(&path, 1)).await.unwrap();
    fill_critical(&store).await;
    store.put_peer(PeerEntry::user(1, 1));
    assert!(store.update_dc(2, |d| d.time_offset = -4).await.unwrap());
    assert!(!store.update_dc(5, |d| d.time_offset = 1).await.unwrap());
    assert_eq!(store.dc(2).unwrap().time_offset, -4);
    store.remove_channel_pts(1_111).await.unwrap();
    store.clear_auth().await.unwrap();
    store.shutdown().await.unwrap();

    let store = Store::open(config(&path, 1)).await.unwrap();
    assert_eq!(store.home_dc(), Some(2));
    assert_eq!(store.dcs().len(), 2);
    assert!(
        store
            .dcs()
            .iter()
            .all(|d| d.auth_key.is_none() && d.salts.is_empty())
    );
    assert_eq!(store.self_user(), None);
    assert_eq!(store.update_state(), None);
    assert_eq!(store.channel_states(), Vec::new());
    assert_eq!(store.login_token(), None);
    assert_eq!(store.peer_count(), 0);
    assert!(store.to_string_session().is_none());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn string_session_import_and_export() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(&dir);
    let session = crate::StringSession {
        dc_id: 4,
        addr: "2001:67c:4e8:f004::a".parse().unwrap(),
        port: 443,
        auth_key: Some(auth_key(9)),
    };
    let encoded = session.encode();
    let store = Store::open(config(&path, 1)).await.unwrap();
    store
        .import(SessionData::from(
            &crate::StringSession::decode(&encoded).unwrap(),
        ))
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    let store = Store::open(config(&path, 1)).await.unwrap();
    assert_eq!(store.home_dc(), Some(4));
    assert_eq!(
        store.to_string_session().unwrap().as_str(),
        encoded.as_str()
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn key_file_provider_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("store.key");
    let cfg = StoreConfig::for_account(dir.path(), "work", crate::KeyFile::new(&key_path)).unwrap();
    assert!(cfg.path.ends_with("work.redb"));
    let store = Store::open(cfg.clone()).await.unwrap();
    fill_critical(&store).await;
    store.shutdown().await.unwrap();
    assert!(key_path.exists());

    let store = Store::open(cfg.clone()).await.unwrap();
    assert_critical(&store);
    store.shutdown().await.unwrap();

    // Losing the key file must not look like a fresh, logged-out store.
    std::fs::remove_file(&key_path).unwrap();
    assert!(matches!(
        Store::open(cfg).await,
        Err(StoreError::Key(KeyError::Io { .. }))
    ));
}

#[test]
fn account_paths() {
    let dir = Path::new("/data");
    assert_eq!(
        account_store_path(dir, "work_1").unwrap(),
        PathBuf::from("/data/work_1.redb")
    );
    for bad in ["", "../x", "a/b", ".hidden", "a b"] {
        assert!(account_store_path(dir, bad).is_err(), "{bad:?}");
    }
}
