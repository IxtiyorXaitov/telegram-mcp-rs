//! Pure helpers: the texts the generator prints, label and variable names, `.env` handling and
//! QR expiry arithmetic.

use std::collections::HashMap;
use std::time::Duration;

use tg_auth::CodeDelivery;

/// How many times the QR code is regenerated after expiry before giving up.
pub(crate) const QR_MAX_REFRESHES: u32 = 10;

/// Banner and notice printed before the first prompt.
pub(crate) const INTRO: &str = "\n----- Telegram Session String Generator -----\n\n\
This script will generate a session string for your Telegram account.\n\
The generated session string can be added to your .env file.\n\
\nYour credentials will NOT be stored on any server and are only used for local authentication.\n";

/// Printed when `TELEGRAM_API_ID` or `TELEGRAM_API_HASH` is missing.
pub(crate) const MISSING_CREDENTIALS: &str = "Error: TELEGRAM_API_ID and TELEGRAM_API_HASH must be set in .env file\n\
Create an .env file with your credentials from https://my.telegram.org/apps";

/// Printed when `TELEGRAM_API_ID` is not an integer.
pub(crate) const BAD_API_ID: &str = "Error: TELEGRAM_API_ID must be an integer";

/// Banner shown before the two-step password prompt of the phone login.
pub(crate) const TWO_FA_BANNER: &str = "2FA REQUIRED: Telegram accepted the code and now needs your\n\
cloud password (Settings -> Privacy and Security -> Two-Step Verification).\n\
Type it and press Enter. Input is hidden; this is normal.";

/// `canonical_account_label`: trimmed, lowercase, dashes folded to underscores.
pub(crate) fn canonical_label(label: &str) -> String {
    label.trim().to_lowercase().replace('-', "_")
}

/// The variable the session string belongs in for a canonical label.
pub(crate) fn env_var_name(label: &str) -> String {
    if label.is_empty() {
        "TELEGRAM_SESSION_STRING".to_owned()
    } else {
        format!("TELEGRAM_SESSION_STRING_{}", label.to_uppercase())
    }
}

/// Where the login code went, as shown in the code prompt.
pub(crate) const fn delivery_hint(delivery: CodeDelivery) -> &'static str {
    match delivery {
        CodeDelivery::App => "inside the Telegram app (chat with 'Telegram')",
        CodeDelivery::Sms => "by SMS",
        CodeDelivery::Call => "by phone call",
        CodeDelivery::FlashCall => "by flash call",
        CodeDelivery::MissedCall => "by missed call",
        CodeDelivery::Email => "by email",
        CodeDelivery::FragmentSms => "by SMS (Fragment)",
        _ => "by Telegram",
    }
}

/// Whether the answer to the phone prompt is a bot token (`123456:ABC...`): it contains a `:`.
pub(crate) fn is_bot_token(input: &str) -> bool {
    input.contains(':')
}

/// Normalizes a phone number: drops `+`, brackets, spaces and dashes. Input that is not all
/// digits afterwards is passed on unchanged so Telegram reports it as invalid.
pub(crate) fn normalize_phone(input: &str) -> String {
    let digits: String = input
        .chars()
        .filter(|c| !matches!(c, '+' | '(' | ')' | '-') && !c.is_whitespace())
        .collect();
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        digits
    } else {
        input.trim().to_owned()
    }
}

/// The block printed after a successful login.
pub(crate) fn success_text(env_var: &str, session: &str) -> String {
    format!(
        "\nAuthentication successful!\n\
         \n----- Your Session String -----\n\
         \n{session}\n\n\
         Add this to your .env file as:\n\
         {env_var}={session}\n\
         \nIMPORTANT: Keep this string private and never share it with anyone!\n"
    )
}

/// `HH:MM:SS` (UTC) of a Unix time, as the generator prints the QR expiry.
pub(crate) fn clock_utc(unix: i64) -> String {
    let secs = unix.rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// How long to wait for a QR token: the time left minus one second, at least one second.
pub(crate) fn wait_for_expiry(expires: i64, now_millis: i128) -> Duration {
    let left_millis = i128::from(expires) * 1000 - now_millis - 1000;
    let millis = u64::try_from(left_millis.max(1000)).unwrap_or(u64::MAX);
    Duration::from_millis(millis)
}

/// The login link drawn as a QR code in Unicode half blocks, two rows per line. Light modules
/// are full blocks so the code reads correctly on the usual dark terminal background; the quiet
/// zone is included. `None` if the link is too long for a QR code.
pub(crate) fn qr_art(url: &str) -> Option<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    Some(
        code.render::<Dense1x2>()
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .quiet_zone(true)
            .build(),
    )
}

/// The QR section: the code, where to scan it, and the expiry.
pub(crate) fn qr_text(url: &str, expires: i64) -> String {
    let code = qr_art(url)
        .unwrap_or_else(|| format!("The link is too long to draw as a QR code:\n  {url}"));
    format!(
        "\n----- QR Code Login -----\n\n{code}\n\n\
         Scan it with the Telegram app on your phone:\n  \
         Settings > Devices > Link Desktop Device\n\
         (The link cannot be opened from a chat; Telegram only accepts it scanned.)\n\n\
         Expires at: {}\n\
         Waiting for you to scan...",
        clock_utc(expires)
    )
}

/// Parses simple `.env` text: `KEY=VALUE` lines, optional
/// `export `, `#` comments, single or double quotes around the value.
pub(crate) fn parse_dotenv(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        out.insert(key.to_owned(), dotenv_value(value.trim()));
    }
    out
}

fn dotenv_value(raw: &str) -> String {
    for quote in ['"', '\''] {
        if let Some(inner) = raw.strip_prefix(quote)
            && let Some(end) = inner.find(quote)
        {
            let inner = inner.get(..end).unwrap_or_default();
            return if quote == '"' {
                inner.replace("\\n", "\n").replace("\\\"", "\"")
            } else {
                inner.to_owned()
            };
        }
    }
    match raw.find(" #") {
        Some(i) => raw.get(..i).unwrap_or(raw).trim_end().to_owned(),
        None => raw.to_owned(),
    }
}

/// `.env` contents with `var=value` replacing the first line that sets `var`, or appended.
pub(crate) fn update_env_contents(contents: &str, var: &str, value: &str) -> String {
    let prefix = format!("{var}=");
    let mut out = String::with_capacity(contents.len() + value.len() + var.len() + 2);
    let mut found = false;
    for line in contents.split_inclusive('\n') {
        if !found && line.starts_with(&prefix) {
            out.push_str(&prefix);
            out.push_str(value);
            out.push('\n');
            found = true;
        } else {
            out.push_str(line);
        }
    }
    if !found {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&prefix);
        out.push_str(value);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_names() {
        assert_eq!(canonical_label("  My-Work "), "my_work");
        assert_eq!(env_var_name(""), "TELEGRAM_SESSION_STRING");
        assert_eq!(env_var_name("my_work"), "TELEGRAM_SESSION_STRING_MY_WORK");
    }

    #[test]
    fn hints() {
        assert_eq!(
            delivery_hint(CodeDelivery::App),
            "inside the Telegram app (chat with 'Telegram')"
        );
        assert_eq!(delivery_hint(CodeDelivery::Call), "by phone call");
        assert_eq!(delivery_hint(CodeDelivery::SmsWord), "by Telegram");
        assert!(is_bot_token("123456:AAH-abc"));
        assert!(!is_bot_token("+15551234567"));
        assert_eq!(normalize_phone(" +1 (555) 123-4567 "), "15551234567");
        assert_eq!(normalize_phone(" abc "), "abc");
    }

    #[test]
    fn success_block() {
        assert_eq!(
            success_text("TELEGRAM_SESSION_STRING_WORK", "1AbC="),
            "\nAuthentication successful!\n\n----- Your Session String -----\n\n1AbC=\n\n\
             Add this to your .env file as:\nTELEGRAM_SESSION_STRING_WORK=1AbC=\n\n\
             IMPORTANT: Keep this string private and never share it with anyone!\n"
        );
    }

    #[test]
    fn qr_times() {
        assert_eq!(clock_utc(1_700_000_000), "22:13:20");
        assert_eq!(clock_utc(0), "00:00:00");
        assert_eq!(wait_for_expiry(100, 70_000), Duration::from_secs(29));
        assert_eq!(wait_for_expiry(100, 99_900), Duration::from_secs(1));
        assert_eq!(wait_for_expiry(100, 200_000), Duration::from_secs(1));
        let text = qr_text("tg://login?token=abc", 0);
        assert!(text.contains('\u{2588}'), "the QR code is drawn");
        assert!(text.contains("Settings > Devices > Link Desktop Device"));
        assert!(text.ends_with("Expires at: 00:00:00\nWaiting for you to scan..."));
    }

    #[test]
    fn dotenv() {
        let env = parse_dotenv(
            "# comment\nTELEGRAM_API_ID=123\nexport TELEGRAM_API_HASH = \"ab#c\" \n\
             X='y z'\nY=plain # note\nbroken\n=v\n",
        );
        assert_eq!(env.get("TELEGRAM_API_ID").map(String::as_str), Some("123"));
        assert_eq!(
            env.get("TELEGRAM_API_HASH").map(String::as_str),
            Some("ab#c")
        );
        assert_eq!(env.get("X").map(String::as_str), Some("y z"));
        assert_eq!(env.get("Y").map(String::as_str), Some("plain"));
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn env_update() {
        assert_eq!(
            update_env_contents("A=1\nS=old\nS=older\n", "S", "new"),
            "A=1\nS=new\nS=older\n"
        );
        assert_eq!(update_env_contents("A=1", "S", "v"), "A=1\nS=v\n");
        assert_eq!(update_env_contents("", "S", "v"), "S=v\n");
        assert_eq!(update_env_contents("SX=1\n", "S", "v"), "SX=1\nS=v\n");
    }
}
