//! Logging in: phone code, two-step password (SRP), bot token and QR token.
//!
//! Each function maps to one step of the flow; prompting the user is left to the caller (the
//! `login` command of the binary). Successful sign-ins mark the client as authorized.

use tg_client::{Client, Error, Network, Store};
use tg_crypto::dh::SafePrimeCache;
use tg_crypto::srp::{SrpInput, compute_check};
use tl_api::{enums, functions, types};

/// How the login code was delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeDelivery {
    /// A message in another logged-in Telegram app.
    App,
    /// Plain SMS.
    Sms,
    /// A phone call that reads the code.
    Call,
    /// A flash call (the code is the caller's number).
    FlashCall,
    /// A missed call (the code is the last digits of the caller's number).
    MissedCall,
    /// An email.
    Email,
    /// An SMS through Fragment.
    FragmentSms,
    /// Firebase-backed SMS.
    FirebaseSms,
    /// An SMS with a word.
    SmsWord,
    /// An SMS with a phrase.
    SmsPhrase,
    /// The account must set up a login email first.
    EmailSetupRequired,
    /// Something this version does not know.
    Other,
}

impl CodeDelivery {
    fn of(t: &enums::auth::SentCodeType) -> Self {
        use enums::auth::SentCodeType as T;
        match t {
            T::App(_) => Self::App,
            T::Sms(_) => Self::Sms,
            T::Call(_) => Self::Call,
            T::FlashCall(_) => Self::FlashCall,
            T::MissedCall(_) => Self::MissedCall,
            T::EmailCode(_) => Self::Email,
            T::SetUpEmailRequired(_) => Self::EmailSetupRequired,
            T::FragmentSms(_) => Self::FragmentSms,
            T::FirebaseSms(_) => Self::FirebaseSms,
            T::SmsWord(_) => Self::SmsWord,
            T::SmsPhrase(_) => Self::SmsPhrase,
            _ => Self::Other,
        }
    }

    /// The hint shown to the user after "The code was sent …".
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::App => "inside the Telegram app",
            Self::Sms => "by SMS",
            Self::Call => "by a phone call",
            Self::FlashCall => "by a flash call",
            Self::MissedCall => "by a missed call",
            Self::Email => "by email",
            Self::FragmentSms => "by SMS (Fragment)",
            _ => "by Telegram",
        }
    }
}

/// State between [`request_code`] and [`sign_in`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeToken {
    /// Phone number as given.
    pub phone: String,
    /// `phone_code_hash`.
    pub hash: String,
    /// How the code was sent.
    pub delivery: CodeDelivery,
    /// Seconds before another delivery method may be requested.
    pub timeout: Option<i32>,
}

/// Result of [`request_code`].
#[derive(Debug, Clone)]
pub enum CodeRequest {
    /// A code was sent.
    Sent(CodeToken),
    /// The server authorized right away (future auth tokens).
    LoggedIn(Box<enums::User>),
}

/// A sign-in step that did not end with a logged-in user.
#[derive(Debug, thiserror::Error)]
pub enum SignInError {
    /// The account has a two-step password; continue with [`password_token`] and
    /// [`check_password`].
    #[error("two-step verification is enabled and a password is required")]
    PasswordRequired,
    /// The phone number has no account; this client does not create accounts.
    #[error("the phone number is not registered")]
    SignUpRequired,
    /// `PHONE_CODE_INVALID`.
    #[error("the code is invalid")]
    InvalidCode,
    /// `PHONE_CODE_EXPIRED`.
    #[error("the code has expired")]
    CodeExpired,
    /// `PASSWORD_HASH_INVALID`.
    #[error("the password is invalid")]
    InvalidPassword,
    /// The account has no password set although one was expected.
    #[error("the account has no password")]
    NoPassword,
    /// The server uses a password algorithm this client does not implement.
    #[error("unsupported password algorithm")]
    UnsupportedAlgorithm,
    /// An answer this client cannot use (or a local failure).
    #[error("{0}")]
    Unexpected(String),
    /// Any other failure.
    #[error(transparent)]
    Other(#[from] Error),
}

fn classify(e: Error) -> SignInError {
    if let Error::Rpc(r) = &e {
        match r.message.as_str() {
            "SESSION_PASSWORD_NEEDED" => return SignInError::PasswordRequired,
            "PHONE_CODE_INVALID" => return SignInError::InvalidCode,
            "PHONE_CODE_EXPIRED" => return SignInError::CodeExpired,
            "PASSWORD_HASH_INVALID" => return SignInError::InvalidPassword,
            _ => {}
        }
    }
    SignInError::Other(e)
}

fn authorized<N: Network, S: Store>(
    client: &Client<N, S>,
    auth: enums::auth::Authorization,
) -> Result<enums::User, SignInError> {
    match auth {
        enums::auth::Authorization::Authorization(a) => {
            client.set_authorized(true);
            Ok(a.user)
        }
        _ => Err(SignInError::SignUpRequired),
    }
}

/// Sends a login code to `phone` (`auth.sendCode`). Follows `PHONE_MIGRATE`.
///
/// # Errors
/// RPC errors such as `PHONE_NUMBER_INVALID` or a flood wait ([`SignInError::Other`]).
pub async fn request_code<N: Network, S: Store>(
    client: &Client<N, S>,
    phone: &str,
    api_hash: &str,
) -> Result<CodeRequest, SignInError> {
    let api_id = client.api_id();
    let sent = client
        .invoke(&functions::auth::SendCode {
            phone_number: phone.to_owned(),
            api_id,
            api_hash: api_hash.to_owned(),
            settings: enums::CodeSettings::CodeSettings(Box::new(types::CodeSettings {
                allow_flashcall: false,
                current_number: false,
                allow_app_hash: false,
                allow_missed_call: false,
                allow_firebase: false,
                unknown_number: false,
                logout_tokens: None,
                token: None,
                app_sandbox: None,
            })),
        })
        .await?;
    match sent {
        enums::auth::SentCode::SentCode(s) => Ok(CodeRequest::Sent(CodeToken {
            phone: phone.to_owned(),
            hash: s.phone_code_hash,
            delivery: CodeDelivery::of(&s.r#type),
            timeout: s.timeout,
        })),
        enums::auth::SentCode::Success(s) => match s.authorization {
            enums::auth::Authorization::Authorization(a) => {
                client.set_authorized(true);
                Ok(CodeRequest::LoggedIn(Box::new(a.user)))
            }
            _ => Err(SignInError::Unexpected("sign-up required".into())),
        },
        _ => Err(SignInError::Unexpected(
            "this phone number needs a paid login, which is not supported".into(),
        )),
    }
}

/// Signs in with the received code (`auth.signIn`).
///
/// # Errors
/// [`SignInError::PasswordRequired`] when a two-step password follows; see [`SignInError`].
pub async fn sign_in<N: Network, S: Store>(
    client: &Client<N, S>,
    token: &CodeToken,
    code: &str,
) -> Result<enums::User, SignInError> {
    let auth = client
        .invoke(&functions::auth::SignIn {
            phone_number: token.phone.clone(),
            phone_code_hash: token.hash.clone(),
            phone_code: Some(code.to_owned()),
            email_verification: None,
        })
        .await
        .map_err(classify)?;
    authorized(client, auth)
}

/// Current password settings (`account.getPassword`).
///
/// # Errors
/// RPC failures.
pub async fn password_token<N: Network, S: Store>(
    client: &Client<N, S>,
) -> Result<types::account::Password, SignInError> {
    let answer = client.invoke(&functions::account::GetPassword).await?;
    let enums::account::Password::Password(p) = answer else {
        return Err(SignInError::Unexpected(
            "unknown account.Password answer".into(),
        ));
    };
    Ok(*p)
}

/// Computes the SRP proof for `password`. CPU heavy (PBKDF2): run it off the async threads.
///
/// # Errors
/// [`SignInError::NoPassword`], [`SignInError::UnsupportedAlgorithm`], or bad server
/// parameters.
pub fn password_check(
    token: &types::account::Password,
    password: &str,
    random_a: &[u8; 256],
    primes: &mut SafePrimeCache,
) -> Result<enums::InputCheckPasswordSRP, SignInError> {
    let (Some(algo), Some(srp_b), Some(srp_id)) = (&token.current_algo, &token.srp_B, token.srp_id)
    else {
        return Err(SignInError::NoPassword);
    };
    let enums::PasswordKdfAlgo::SHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow(algo) = algo
    else {
        return Err(SignInError::UnsupportedAlgorithm);
    };
    let answer = compute_check(
        &SrpInput {
            password: password.as_bytes(),
            salt1: &algo.salt1,
            salt2: &algo.salt2,
            g: algo.g,
            p: &algo.p,
            srp_b,
            random_a,
        },
        primes,
    )
    .map_err(|e| {
        SignInError::Unexpected(format!("bad password parameters from the server: {e}"))
    })?;
    Ok(enums::InputCheckPasswordSRP::InputCheckPasswordSRP(
        Box::new(types::InputCheckPasswordSRP {
            srp_id,
            A: answer.g_a.to_vec(),
            M1: answer.m1.to_vec(),
        }),
    ))
}

/// Finishes a login with the two-step password (`account.getPassword` + `auth.checkPassword`).
///
/// # Errors
/// [`SignInError::InvalidPassword`] and the errors of [`password_check`].
pub async fn check_password<N: Network, S: Store>(
    client: &Client<N, S>,
    password: &str,
) -> Result<enums::User, SignInError> {
    let token = password_token(client).await?;
    let password = zeroize::Zeroizing::new(password.to_owned());
    let check = tokio::task::spawn_blocking(move || {
        let mut random_a = zeroize::Zeroizing::new([0u8; 256]);
        getrandom::fill(&mut *random_a)
            .map_err(|e| SignInError::Unexpected(format!("random number generator failed: {e}")))?;
        password_check(&token, &password, &random_a, &mut SafePrimeCache::default())
    })
    .await
    .map_err(|e| SignInError::Unexpected(format!("password check task failed: {e}")))??;
    let auth = client
        .invoke(&functions::auth::CheckPassword { password: check })
        .await
        .map_err(classify)?;
    authorized(client, auth)
}

/// Logs in as a bot (`auth.importBotAuthorization`).
///
/// # Errors
/// RPC errors such as `ACCESS_TOKEN_INVALID`.
pub async fn bot_sign_in<N: Network, S: Store>(
    client: &Client<N, S>,
    bot_token: &str,
    api_hash: &str,
) -> Result<enums::User, SignInError> {
    let auth = client
        .invoke(&functions::auth::ImportBotAuthorization {
            flags: 0,
            api_id: client.api_id(),
            api_hash: api_hash.to_owned(),
            bot_auth_token: bot_token.to_owned(),
        })
        .await
        .map_err(classify)?;
    authorized(client, auth)
}

/// A QR login token to show to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrToken {
    /// Raw token.
    pub token: Vec<u8>,
    /// Unix time it expires at.
    pub expires: i32,
}

impl QrToken {
    /// `tg://login?token=<urlsafe base64>`, the link shown as a QR code.
    #[must_use]
    pub fn url(&self) -> String {
        use base64::Engine as _;
        format!(
            "tg://login?token={}",
            base64::engine::general_purpose::URL_SAFE.encode(&self.token)
        )
    }
}

/// Result of a QR export.
#[derive(Debug, Clone)]
pub enum QrState {
    /// Show this token and wait for `updateLoginToken`, then export again.
    Pending(QrToken),
    /// The token was accepted.
    LoggedIn(Box<enums::User>),
}

/// Exports a QR login token, or completes the login if it was already scanned
/// (`auth.exportLoginToken`, following `loginTokenMigrateTo`).
///
/// # Errors
/// [`SignInError::PasswordRequired`] after scanning when the account has a password.
pub async fn qr_export<N: Network, S: Store>(
    client: &Client<N, S>,
    api_hash: &str,
    except_ids: &[i64],
) -> Result<QrState, SignInError> {
    let token = client
        .invoke(&functions::auth::ExportLoginToken {
            api_id: client.api_id(),
            api_hash: api_hash.to_owned(),
            except_ids: except_ids.to_vec(),
        })
        .await
        .map_err(classify)?;
    qr_result(client, token).await
}

async fn qr_result<N: Network, S: Store>(
    client: &Client<N, S>,
    token: enums::auth::LoginToken,
) -> Result<QrState, SignInError> {
    match token {
        enums::auth::LoginToken::LoginToken(t) => Ok(QrState::Pending(QrToken {
            token: t.token,
            expires: t.expires,
        })),
        enums::auth::LoginToken::MigrateTo(m) => {
            client.switch_home_dc(m.dc_id).await?;
            let token = client
                .invoke(&functions::auth::ImportLoginToken { token: m.token })
                .await
                .map_err(classify)?;
            Box::pin(qr_result(client, token)).await
        }
        enums::auth::LoginToken::Success(s) => {
            authorized(client, s.authorization).map(|u| QrState::LoggedIn(Box::new(u)))
        }
        _ => Err(SignInError::Unexpected("unknown login token answer".into())),
    }
}

/// Logs out (`auth.logOut`) and marks the client as logged out.
///
/// # Errors
/// RPC failures.
pub async fn log_out<N: Network, S: Store>(client: &Client<N, S>) -> Result<(), Error> {
    client.invoke(&functions::auth::LogOut).await?;
    client.set_authorized(false);
    Ok(())
}

#[cfg(test)]
mod tests;
