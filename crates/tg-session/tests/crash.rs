//! Crash safety with a real process crash: a child process writes to a store and aborts
//! without any shutdown; the parent then reopens the store.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::arithmetic_side_effects,
    missing_docs
)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use tg_session::{
    AuthKey, DcAuth, PeerEntry, PeerKind, StaticKey, Store, StoreConfig, StoreKey, UpdateState,
};

const CHILD_DIR_ENV: &str = "TG_SESSION_CRASH_TEST_DIR";

fn config(dir: &Path) -> StoreConfig {
    let mut config = StoreConfig::new(
        dir.join("acc.redb"),
        StaticKey(StoreKey::from_bytes([3; 32])),
    );
    config.group_commit_delay = Duration::from_millis(5);
    config.durable_flush_interval = Duration::from_millis(20);
    config
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Runs inside the child process only; a no-op when run directly.
#[test]
#[ignore = "helper for writes_survive_process_abort, runs in a child process"]
fn crash_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR_ENV) else {
        return;
    };
    runtime().block_on(async {
        let store = Store::open(config(Path::new(&dir))).await.unwrap();
        let dc = DcAuth::new(2, "149.154.167.51".parse().unwrap(), 443)
            .with_auth_key(AuthKey::from_bytes([0x11; 256]));
        store.put_dc(dc).await.unwrap();
        store.set_home_dc(2).await.unwrap();
        // A cache write followed by enough idle time for the periodic durable flush.
        store.put_peer(PeerEntry::user(5, 55).with_username("cached"));
        tokio::time::sleep(Duration::from_millis(400)).await;
        store
            .set_update_state(UpdateState {
                pts: 321,
                qts: 0,
                date: 1_700_000_000,
                seq: 4,
            })
            .await
            .unwrap();
        // Die with the file open and the writer task alive.
        std::process::abort();
    });
}

#[test]
fn writes_survive_process_abort() {
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--ignored", "--test-threads=1"])
        .env(CHILD_DIR_ENV, dir.path())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "the child process should have aborted");

    runtime().block_on(async {
        let store = Store::open(config(dir.path())).await.unwrap();
        assert_eq!(store.home_dc(), Some(2));
        let dc = store.dc(2).unwrap();
        assert_eq!(dc.auth_key.unwrap().as_bytes(), &[0x11; 256]);
        assert_eq!(store.update_state().unwrap().pts, 321);
        let peer = store.peer(PeerKind::User, 5).unwrap();
        assert_eq!(peer.usernames, vec!["cached".to_owned()]);
        store.shutdown().await.unwrap();
    });
}
