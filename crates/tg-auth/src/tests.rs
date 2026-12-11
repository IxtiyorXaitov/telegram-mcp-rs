#![allow(clippy::unwrap_used)]

use tg_crypto::dh::SafePrimeCache;
use tl_api::{enums, types};

use super::*;

#[test]
fn qr_url_is_urlsafe_base64_with_padding() {
    let t = QrToken {
        token: vec![0xfb, 0xff, 0x01, 0x02],
        expires: 0,
    };
    assert_eq!(t.url(), "tg://login?token=-_8BAg==");
}

#[test]
fn hints_follow_the_reference_generator() {
    assert_eq!(CodeDelivery::App.hint(), "inside the Telegram app");
    assert_eq!(CodeDelivery::FragmentSms.hint(), "by SMS (Fragment)");
    assert_eq!(CodeDelivery::Other.hint(), "by Telegram");
}

fn token(algo: Option<enums::PasswordKdfAlgo>) -> types::account::Password {
    types::account::Password {
        has_recovery: false,
        has_secure_values: false,
        has_password: algo.is_some(),
        current_algo: algo,
        srp_B: Some(vec![1; 256]),
        srp_id: Some(7),
        hint: None,
        email_unconfirmed_pattern: None,
        new_algo: enums::PasswordKdfAlgo::Unknown,
        new_secure_algo: enums::SecurePasswordKdfAlgo::Unknown,
        secure_random: Vec::new(),
        pending_reset_date: None,
        login_email_pattern: None,
    }
}

#[test]
fn password_check_rejects_missing_or_unknown_algorithms() {
    let mut cache = SafePrimeCache::default();
    let a = [3u8; 256];
    assert!(matches!(
        password_check(&token(None), "x", &a, &mut cache),
        Err(SignInError::NoPassword)
    ));
    assert!(matches!(
        password_check(
            &token(Some(enums::PasswordKdfAlgo::Unknown)),
            "x",
            &a,
            &mut cache
        ),
        Err(SignInError::UnsupportedAlgorithm)
    ));
}
