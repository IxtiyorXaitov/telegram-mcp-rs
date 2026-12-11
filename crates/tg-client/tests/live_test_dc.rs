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
