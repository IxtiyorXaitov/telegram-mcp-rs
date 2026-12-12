//! Talks to Telegram's public test servers. Run by hand:
//! `cargo test -p tg-client --test live_test_dc -- --ignored --nocapture`.
//! Creates a throwaway auth key on test DC 2; no account is involved.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::panic
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tg_client::{Client, ClientConfig, DcAuth, Store, TcpNetwork};
use tg_net::{Connector, DcEnvironment};

#[derive(Default, Clone)]
struct Mem(Arc<Mutex<HashMap<i32, DcAuth>>>);

impl Store for Mem {
    fn home_dc(&self) -> Option<i32> {
        None
    }
    fn auth(&self, dc_id: i32) -> Option<DcAuth> {
        self.0.lock().unwrap().get(&dc_id).cloned()
    }
    async fn save_auth(&self, dc_id: i32, auth: DcAuth) {
        self.0.lock().unwrap().insert(dc_id, auth);
    }
    async fn save_home_dc(&self, _: i32) {}
    async fn drop_auth(&self, dc_id: i32) {
        self.0.lock().unwrap().remove(&dc_id);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs network access"]
async fn connects_to_test_dc() {
    let api_id = std::env::var("TG_API_ID")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let net = TcpNetwork::new(Connector::new(None), DcEnvironment::Test, false);
    let store = Mem::default();
    let (client, _updates) = Client::connect(ClientConfig::new(api_id), net, store.clone())
        .await
        .expect("connect");
    let config = client.config().expect("config");
    println!(
        "this_dc={} test_mode={} dc_options={}",
        config.this_dc,
        config.test_mode,
        config.dc_options.len()
    );
    assert!(config.test_mode);
    assert!(store.auth(2).is_some());
    // A second call over the same connection.
    let nearest = client
        .invoke(&tl_api::functions::help::GetNearestDc)
        .await
        .expect("nearest");
    println!("{nearest:?}");
    client.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs network access"]
async fn every_transport_works() {
    use tg_net::TransportKind::{Abridged, Full, Intermediate, PaddedIntermediate};
    for (kind, obfuscated) in [
        (Full, false),
        (Abridged, false),
        (Intermediate, false),
        (Abridged, true),
        (PaddedIntermediate, true),
    ] {
        let net = TcpNetwork::new(Connector::new(None), DcEnvironment::Test, false)
            .with_transport(kind, obfuscated);
        let (client, _updates) = Client::connect(ClientConfig::new(1), net, Mem::default())
            .await
            .unwrap_or_else(|e| panic!("{kind:?} obfuscated={obfuscated}: {e}"));
        client
            .invoke(&tl_api::functions::help::GetNearestDc)
            .await
            .unwrap();
        println!("{kind:?} obfuscated={obfuscated}: ok");
        client.disconnect().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs network access"]
async fn auth_key_survives_a_restart() {
    use tg_client::SessionStore;
    use tg_session::{StaticKey, StoreConfig, StoreKey};

    let dir = std::env::temp_dir().join(format!("tg-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.redb");
    let open = || async {
        let cfg = StoreConfig::new(&path, StaticKey(StoreKey::from_bytes([9; 32])));
        let store = Arc::new(tg_session::Store::open(cfg).await.unwrap());
        SessionStore::new(store, DcEnvironment::Test)
    };

    let store = open().await;
    let net = TcpNetwork::new(Connector::new(None), DcEnvironment::Test, false);
    let (client, _u) = Client::connect(ClientConfig::new(1), net, store.clone())
        .await
        .unwrap();
    let key = store.auth(2).unwrap().auth_key;
    client.disconnect().await;
    store.session().shutdown().await.unwrap();
    drop(store);

    let store = open().await;
    assert_eq!(store.auth(2).unwrap().auth_key, key);
    let net = TcpNetwork::new(Connector::new(None), DcEnvironment::Test, false);
    let (client, _u) = Client::connect(ClientConfig::new(1), net, store.clone())
        .await
        .unwrap();
    client
        .invoke(&tl_api::functions::help::GetNearestDc)
        .await
        .unwrap();
    assert_eq!(
        store.auth(2).unwrap().auth_key,
        key,
        "no new key was created"
    );
    client.disconnect().await;
    store.session().shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
