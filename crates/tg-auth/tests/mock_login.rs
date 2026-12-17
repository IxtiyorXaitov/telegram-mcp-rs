//! Login flows against the scripted Telegram server: the requests each step sends and how the
//! answers and errors come back.

#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

use serde_json::{Value, json};
use tg_auth::{
    CodeDelivery, CodeRequest, CodeToken, QrState, SignInError, check_password, password_check,
    password_token, qr_export, request_code, sign_in,
};
use tg_client::testkit::{self, MockTelegram, Reply};
use tg_crypto::dh::SafePrimeCache;

/// A known SRP case: password, salts, server value, client secret and the expected proof.
const PASSWORD: &str = "234567";
const SALT1: &str =
    "5f483c38bd0986e7cdc95ae138ef4f49b951c1f81c713fecdef3af692cec4b4716ac9b770a195ebe";
const SALT2: &str = "b616fc6bbedf511119c5ed34629527f1";
const SRP_B: &str = "93f70ebd50f6426aca2568769599f91f24d01284cc51a449e62dcc1527dfe50126b2aa44238e4fb2331419ed4aebf1a0ae15e03abd18bfc52ca6baec564c13b5a1d2e357799897757bb736fdc2ceb1b56aacf19ab3548d6d922a522f0b51f40124c3bc9936aff3e1dcfbea39ac9ad2addc6af0ad30783278bbb84cab0ed8464b0ffeb2b0c93a39a5d97dba0105672ca5475373d8d23e54a6ac9bed9519e8bef4f00719f5ad56151be5537648df2f8e3e7265cb57fb94a054ce2a82b8cc664ad060e0d6c6df1879345440eb977fa0f2d36f31a253d8917732f133d40033a34b6152969b600d59cdabfea2ab2393ad659e56d66e13605b1f61e48e3cd65c0f58ac";
const RANDOM_A: &str = "bf31574f34fce1e53891c59b7f62468a0ca682da8585df8de0a18873359755fbb1818878a9ee919bb1e94d20c5f0607e02a33176199bf3220256c9ea1a69f395a515d20539d88cda750a5252fb864f573f2b032f3b467d08b34fd9c89d1c5d06278e113e51d4e893c1c027455af4653f096607a4156d94fb8e1dc7cee5bfe32850982f941ae4414e83bf22df56270b43b7ccc44c26d40886464da8e344a8540795b8f69b8f508552a723cd6931e1d69204e8e9dc056f0a2a10a0d7951e355f3edef5a5e18a9091295a51eb9db10b8b0d30489c8d29bc0cd86e97781f5e30c5b6bfe7caf4aae81b282e653ac48aa1a8fde789722bc04f4320cd9f86849fe05ca4";
const EXPECTED_A: &str = "0fa12bc655b1187a28296a69ae565d682782e0ceb05a089c0c41c1dce983dc7f4a53434ea78e065d9e1cb60e427b4468a4780609feba2f55654ee2efe0aeb72edafde2652e26ed5b4d4baad9d2a381806af63416bf6263df45a43d85be5401bc223ebfac09421caddd7e260bd6b86542133c048d6cd54b38d8e2ccdf6b550e875b1353a4acfe3292ffb56a0f58b2a39027c9bfdd91fd4c531d23c77d6e8f7d583eaeea316dedded69935296ce7ea34e9be6ef2fbd829eac4c9bd646dc1563e47f77b91431ca002cf79fc149d968272835c15ca1c6b2c5e03712a2e1b5d52f5e4faa1c16cb177fafd96a6aa5b4b3f4c649915644b63855cfb38561ff17fedfb8a";
const EXPECTED_M1: &str = "4d7af412c5a2e7b15467376bd118b853604e687b31f51c4980c4d7c1876613e3";

fn bytes(hex_text: &str) -> Value {
    json!(hex::decode(hex_text).unwrap())
}

fn me() -> Value {
    json!({"_": "user", "self": true, "id": 42, "access_hash": 1, "first_name": "Me"})
}

fn authorization() -> Value {
    json!({"_": "auth.authorization", "user": me()})
}

/// `account.password` with the known SRP parameters.
fn password_settings() -> Value {
    json!({
        "_": "account.password",
        "has_password": true,
        "current_algo": {
            "_": "passwordKdfAlgoSHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow",
            "salt1": bytes(SALT1),
            "salt2": bytes(SALT2),
            "g": 3,
            "p": json!(tg_crypto::dh::known_dh_prime().to_vec()),
        },
        "srp_B": bytes(SRP_B),
        "srp_id": 77,
        "hint": "digits",
        "new_algo": {"_": "passwordKdfAlgoUnknown"},
        "new_secure_algo": {"_": "securePasswordKdfAlgoUnknown"},
    })
}

/// A client that is connected but not logged in.
async fn guest(
    tg: &MockTelegram,
) -> tg_client::Client<tg_client::TcpNetwork, tg_client::SessionStore> {
    let (client, _incoming) = testkit::connect(tg, testkit::store().await).await;
    client
}

fn token() -> CodeToken {
    CodeToken {
        phone: "+15550001".into(),
        hash: "abc".into(),
        delivery: CodeDelivery::Sms,
        timeout: None,
    }
}

#[tokio::test]
async fn request_code_sends_the_phone_and_app_and_reads_the_delivery() {
    let tg = MockTelegram::new();
    tg.on(
        "auth.sendCode",
        &json!({"_": "auth.sentCode", "type": {"_": "auth.sentCodeTypeSms", "length": 5},
            "phone_code_hash": "abc", "timeout": 60}),
    );
    let client = guest(&tg).await;
    let CodeRequest::Sent(t) = request_code(&client, "+15550001", "hash123").await.unwrap() else {
        panic!("no code sent");
    };
    assert_eq!(
        t,
        CodeToken {
            phone: "+15550001".into(),
            hash: "abc".into(),
            delivery: CodeDelivery::Sms,
            timeout: Some(60),
        }
    );
    let sent = tg.sent_once("auth.sendCode");
    assert_eq!(sent["phone_number"], "+15550001");
    assert_eq!(sent["api_id"], 1);
    assert_eq!(sent["api_hash"], "hash123");
    assert_eq!(sent["settings"]["_"], "codeSettings");
    assert!(!client.is_authorized());
}

#[tokio::test]
async fn request_code_follows_phone_migrate() {
    let tg = MockTelegram::new();
    tg.once_fn("auth.sendCode", |_| Reply::error(303, "PHONE_MIGRATE_4"));
    tg.on(
        "auth.sendCode",
        &json!({"_": "auth.sentCode", "type": {"_": "auth.sentCodeTypeApp", "length": 5},
            "phone_code_hash": "h"}),
    );
    let client = guest(&tg).await;
    let CodeRequest::Sent(t) = request_code(&client, "+15550001", "x").await.unwrap() else {
        panic!("no code sent");
    };
    assert_eq!(t.delivery, CodeDelivery::App);
    assert_eq!(client.home_dc().await, Some(4));
    assert_eq!(tg.sent("auth.sendCode").len(), 2);
}

#[tokio::test]
async fn request_code_can_log_in_at_once_or_fail() {
    let tg = MockTelegram::new();
    tg.once(
        "auth.sendCode",
        &json!({"_": "auth.sentCodeSuccess", "authorization": authorization()}),
    );
    tg.once(
        "auth.sendCode",
        &json!({"_": "auth.sentCodePaymentRequired", "store_product": "p", "phone_code_hash": "h"}),
    );
    tg.fail("auth.sendCode", 400, "PHONE_NUMBER_INVALID");
    let client = guest(&tg).await;
    let CodeRequest::LoggedIn(user) = request_code(&client, "+1", "x").await.unwrap() else {
        panic!("not logged in");
    };
    assert!(matches!(*user, tl_api::enums::User::User(ref u) if u.id == 42));
    assert!(client.is_authorized());
    let paid = request_code(&client, "+1", "x").await.unwrap_err();
    assert!(matches!(paid, SignInError::Unexpected(ref m) if m.contains("paid login")));
    let invalid = request_code(&client, "+1", "x").await.unwrap_err();
    assert!(
        invalid.to_string().contains("PHONE_NUMBER_INVALID"),
        "{invalid}"
    );
}

#[tokio::test]
async fn sign_in_sends_the_code_and_marks_the_client_logged_in() {
    let tg = MockTelegram::new();
    tg.on("auth.signIn", &authorization());
    let client = guest(&tg).await;
    let user = sign_in(&client, &token(), "12345").await.unwrap();
    assert!(matches!(user, tl_api::enums::User::User(ref u) if u.id == 42));
    assert!(client.is_authorized());
    assert_eq!(
        tg.sent_once("auth.signIn"),
        json!({"_": "auth.signIn", "phone_number": "+15550001", "phone_code_hash": "abc",
            "phone_code": "12345"})
    );
}

#[tokio::test]
async fn sign_in_errors_are_classified() {
    let cases = [
        ("SESSION_PASSWORD_NEEDED", 401),
        ("PHONE_CODE_INVALID", 400),
        ("PHONE_CODE_EXPIRED", 400),
    ];
    for (message, code) in cases {
        let tg = MockTelegram::new();
        tg.fail("auth.signIn", code, message);
        let client = guest(&tg).await;
        let err = sign_in(&client, &token(), "1").await.unwrap_err();
        let ok = match message {
            "SESSION_PASSWORD_NEEDED" => matches!(err, SignInError::PasswordRequired),
            "PHONE_CODE_INVALID" => matches!(err, SignInError::InvalidCode),
            _ => matches!(err, SignInError::CodeExpired),
        };
        assert!(ok, "{message}: {err:?}");
        assert!(!client.is_authorized());
    }
    // An unregistered number.
    let tg = MockTelegram::new();
    tg.on(
        "auth.signIn",
        &json!({"_": "auth.authorizationSignUpRequired"}),
    );
    let client = guest(&tg).await;
    let err = sign_in(&client, &token(), "1").await.unwrap_err();
    assert!(matches!(err, SignInError::SignUpRequired), "{err:?}");
}

#[test]
fn password_check_matches_the_known_srp_case() {
    let settings: tl_api::enums::account::Password = {
        use tl_api::runtime::Deserializable as _;
        let b = testkit::tl_json::encode(&password_settings()).unwrap();
        tl_api::enums::account::Password::from_bytes(&b).unwrap()
    };
    let tl_api::enums::account::Password::Password(settings) = settings else {
        panic!("not a password");
    };
    let random_a: [u8; 256] = hex::decode(RANDOM_A).unwrap().try_into().unwrap();
    let check = password_check(
        &settings,
        PASSWORD,
        &random_a,
        &mut SafePrimeCache::default(),
    )
    .unwrap();
    let tl_api::enums::InputCheckPasswordSRP::InputCheckPasswordSRP(check) = check else {
        panic!("empty check");
    };
    assert_eq!(check.srp_id, 77);
    assert_eq!(hex::encode(&check.A), EXPECTED_A);
    assert_eq!(hex::encode(&check.M1), EXPECTED_M1);
}

#[tokio::test]
async fn check_password_sends_an_srp_proof() {
    let tg = MockTelegram::new();
    tg.on("account.getPassword", &password_settings());
    tg.on("auth.checkPassword", &authorization());
    let client = guest(&tg).await;
    let settings = password_token(&client).await.unwrap();
    assert_eq!(settings.hint.as_deref(), Some("digits"));
    let user = check_password(&client, PASSWORD).await.unwrap();
    assert!(matches!(user, tl_api::enums::User::User(ref u) if u.id == 42));
    assert!(client.is_authorized());
    let sent = tg.sent_once("auth.checkPassword");
    let check = &sent["password"];
    assert_eq!(check["_"], "inputCheckPasswordSRP");
    assert_eq!(check["srp_id"], 77);
    // A is g^a mod p for a fresh random a, M1 a SHA-256 digest.
    assert_eq!(check["A"].as_str().unwrap().len(), 512);
    assert_eq!(check["M1"].as_str().unwrap().len(), 64);
    assert_ne!(check["A"], json!(EXPECTED_A));
    assert_eq!(
        tg.names(),
        [
            "account.getPassword",
            "account.getPassword",
            "auth.checkPassword"
        ]
    );
}

#[tokio::test]
async fn check_password_errors() {
    // Wrong password.
    let tg = MockTelegram::new();
    tg.on("account.getPassword", &password_settings());
    tg.fail("auth.checkPassword", 400, "PASSWORD_HASH_INVALID");
    let client = guest(&tg).await;
    let err = check_password(&client, "nope").await.unwrap_err();
    assert!(matches!(err, SignInError::InvalidPassword), "{err:?}");
    assert!(!client.is_authorized());

    // No password set: nothing is checked.
    let tg = MockTelegram::new();
    tg.on(
        "account.getPassword",
        &json!({"_": "account.password", "new_algo": {"_": "passwordKdfAlgoUnknown"},
            "new_secure_algo": {"_": "securePasswordKdfAlgoUnknown"}}),
    );
    let client = guest(&tg).await;
    let err = check_password(&client, PASSWORD).await.unwrap_err();
    assert!(matches!(err, SignInError::NoPassword), "{err:?}");
    assert!(tg.sent("auth.checkPassword").is_empty(), "{:?}", tg.names());

    // An algorithm this client does not know.
    let tg = MockTelegram::new();
    let mut settings = password_settings();
    settings["current_algo"] = json!({"_": "passwordKdfAlgoUnknown"});
    tg.on("account.getPassword", &settings);
    let client = guest(&tg).await;
    let err = check_password(&client, PASSWORD).await.unwrap_err();
    assert!(matches!(err, SignInError::UnsupportedAlgorithm), "{err:?}");

    // A server value outside the allowed range is refused before anything is sent.
    let tg = MockTelegram::new();
    let mut settings = password_settings();
    settings["srp_B"] = json!([0]);
    tg.on("account.getPassword", &settings);
    let client = guest(&tg).await;
    let err = check_password(&client, PASSWORD).await.unwrap_err();
    assert!(
        matches!(err, SignInError::Unexpected(ref m) if m.contains("bad password parameters")),
        "{err:?}"
    );
    assert!(tg.sent("auth.checkPassword").is_empty(), "{:?}", tg.names());
}

#[tokio::test]
async fn qr_export_shows_a_token_then_logs_in() {
    let tg = MockTelegram::new();
    tg.once(
        "auth.exportLoginToken",
        &json!({"_": "auth.loginToken", "expires": 1_700_000_030, "token": [1, 2, 3]}),
    );
    tg.once(
        "auth.exportLoginToken",
        &json!({"_": "auth.loginTokenSuccess", "authorization": authorization()}),
    );
    let client = guest(&tg).await;
    let QrState::Pending(t) = qr_export(&client, "hash", &[5]).await.unwrap() else {
        panic!("not pending");
    };
    assert_eq!((t.token, t.expires), (vec![1, 2, 3], 1_700_000_030));
    assert_eq!(
        tg.sent("auth.exportLoginToken")[0],
        json!({"_": "auth.exportLoginToken", "api_id": 1, "api_hash": "hash", "except_ids": [5]})
    );
    let QrState::LoggedIn(user) = qr_export(&client, "hash", &[]).await.unwrap() else {
        panic!("not logged in");
    };
    assert!(matches!(*user, tl_api::enums::User::User(ref u) if u.id == 42));
    assert!(client.is_authorized());
}

#[tokio::test]
async fn qr_export_follows_the_migration_and_asks_for_the_password() {
    let tg = MockTelegram::new();
    tg.on(
        "auth.exportLoginToken",
        &json!({"_": "auth.loginTokenMigrateTo", "dc_id": 4, "token": [9, 9]}),
    );
    tg.fail("auth.importLoginToken", 401, "SESSION_PASSWORD_NEEDED");
    let client = guest(&tg).await;
    let err = qr_export(&client, "hash", &[]).await.unwrap_err();
    assert!(matches!(err, SignInError::PasswordRequired), "{err:?}");
    assert_eq!(client.home_dc().await, Some(4));
    assert_eq!(
        tg.sent_once("auth.importLoginToken"),
        json!({"_": "auth.importLoginToken", "token": "0909"})
    );

    // Migrated and accepted.
    let tg = MockTelegram::new();
    tg.on(
        "auth.exportLoginToken",
        &json!({"_": "auth.loginTokenMigrateTo", "dc_id": 3, "token": [7]}),
    );
    tg.on(
        "auth.importLoginToken",
        &json!({"_": "auth.loginTokenSuccess", "authorization": authorization()}),
    );
    let client = guest(&tg).await;
    let state = qr_export(&client, "hash", &[]).await.unwrap();
    assert!(matches!(state, QrState::LoggedIn(_)));
    assert!(client.is_authorized());
}
