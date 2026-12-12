//! Logs in on Telegram's test servers with a reserved test number (`99966XYYYY`, code = the DC
//! digit five times). Run by hand:
//! `TG_API_ID=… TG_API_HASH=… cargo test -p tg-auth --test live_login -- --ignored --nocapture`.
//! Without credentials it only checks that the server parses our `auth.sendCode`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::panic
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tg_auth::{CodeRequest, SignInError, request_code, sign_in};
use tg_client::{Client, ClientConfig, DcAuth, Error, Store, TcpNetwork};
use tg_net::{Connector, DcEnvironment};

#[derive(Default, Clone)]
struct Mem(Arc<Mutex<HashMap<i32, DcAuth>>>, Arc<Mutex<Option<i32>>>);

impl Store for Mem {
    fn home_dc(&self) -> Option<i32> {
        *self.1.lock().unwrap()
    }
    fn auth(&self, dc_id: i32) -> Option<DcAuth> {
        self.0.lock().unwrap().get(&dc_id).cloned()
    }
    async fn save_auth(&self, dc_id: i32, auth: DcAuth) {
        self.0.lock().unwrap().insert(dc_id, auth);
    }
    async fn save_home_dc(&self, dc_id: i32) {
        *self.1.lock().unwrap() = Some(dc_id);
    }
    async fn drop_auth(&self, dc_id: i32) {
        self.0.lock().unwrap().remove(&dc_id);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs network access"]
async fn login_with_test_number() {
    let creds = std::env::var("TG_API_ID")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .zip(std::env::var("TG_API_HASH").ok());
    let (api_id, api_hash) = creds.clone().unwrap_or((1, "0".repeat(32)));
    let net = TcpNetwork::new(Connector::new(None), DcEnvironment::Test, false);
    let store = Mem::default();
    let (client, _updates) = Client::connect(ClientConfig::new(api_id), net, store.clone())
        .await
        .expect("connect");

    let dc = 2;
    let suffix = std::process::id() % 10_000;
    let phone = format!("99966{dc}{suffix:04}");
    match request_code(&client, &phone, &api_hash).await {
        Err(SignInError::Other(Error::Rpc(e))) if creds.is_none() => {
            println!("without credentials: {}", e.message);
            assert_eq!(e.message, "API_ID_INVALID");
        }
        Ok(CodeRequest::Sent(token)) => {
            println!("code sent {:?} (dc {:?})", token.delivery, store.home_dc());
            let code = dc.to_string().repeat(5);
            match sign_in(&client, &token, &code).await {
                Ok(user) => println!("logged in: {user:?}"),
                Err(SignInError::SignUpRequired) => println!("number is not registered"),
                Err(e) => panic!("sign in: {e}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
    client.disconnect().await;
}
