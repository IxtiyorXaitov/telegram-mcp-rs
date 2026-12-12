//! Peer ids and lookup-key parsing.
//!
//! Telegram uses separate id spaces for users, basic chats and channels. The client (like the
//! Bot API) folds them into one signed "marked" id:
//!
//! | kind    | marked id                       |
//! |---------|---------------------------------|
//! | user    | `id`                            |
//! | chat    | `-id`                           |
//! | channel | `-(1_000_000_000_000 + id)`     |
//!
//! The helpers here never panic: arithmetic saturates on absurd inputs instead of overflowing.

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

/// The offset that turns a channel id into its marked form.
pub const CHANNEL_MARK: i64 = 1_000_000_000_000;

/// Largest chat or channel id that [`get_peer_id`] treats as already bare.
const MAX_BARE_GROUP_ID: i64 = 9_999_999_999;

/// The kind of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PeerKind {
    /// A user or bot.
    User,
    /// A basic group.
    Chat,
    /// A channel, megagroup or gigagroup.
    Channel,
}

impl PeerKind {
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::User => 0,
            Self::Chat => 1,
            Self::Channel => 2,
        }
    }

    pub(crate) fn from_u8(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::User),
            1 => Some(Self::Chat),
            2 => Some(Self::Channel),
            _ => None,
        }
    }
}

/// An input peer reference that can be turned into `InputPeer*` by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputPeerRef {
    /// `inputPeerUser`.
    User {
        /// Bare user id.
        user_id: i64,
        /// Access hash.
        access_hash: i64,
    },
    /// `inputPeerChat`.
    Chat {
        /// Bare chat id.
        chat_id: i64,
    },
    /// `inputPeerChannel`.
    Channel {
        /// Bare channel id.
        channel_id: i64,
        /// Access hash.
        access_hash: i64,
    },
}

impl InputPeerRef {
    /// The marked id of the referenced peer.
    #[must_use]
    pub fn marked_id(&self) -> i64 {
        match *self {
            Self::User { user_id, .. } => marked_id(PeerKind::User, user_id),
            Self::Chat { chat_id } => marked_id(PeerKind::Chat, chat_id),
            Self::Channel { channel_id, .. } => marked_id(PeerKind::Channel, channel_id),
        }
    }
}

/// Marks a bare id. This is the plain formula with no normalisation, see [`get_peer_id`] for
/// the forgiving variant.
#[must_use]
pub fn marked_id(kind: PeerKind, id: i64) -> i64 {
    match kind {
        PeerKind::User => id,
        PeerKind::Chat => id.saturating_neg(),
        PeerKind::Channel => CHANNEL_MARK.saturating_add(id).saturating_neg(),
    }
}

/// Splits a marked id into `(bare id, kind)`.
///
/// Non-negative ids are users. A negative id whose magnitude is strictly greater than
/// `1_000_000_000_000` is a channel; anything else negative is a chat. So
/// `-1_000_000_000_000` itself resolves to chat `1_000_000_000_000`.
#[must_use]
pub fn resolve_id(marked: i64) -> (i64, PeerKind) {
    if marked >= 0 {
        return (marked, PeerKind::User);
    }
    let magnitude = i128::from(marked).saturating_neg();
    if magnitude > i128::from(CHANNEL_MARK) {
        let bare = magnitude.saturating_sub(i128::from(CHANNEL_MARK));
        (i64::try_from(bare).unwrap_or(i64::MAX), PeerKind::Channel)
    } else {
        (i64::try_from(magnitude).unwrap_or(i64::MAX), PeerKind::Chat)
    }
}

/// The marked id of a `Peer*` object of the given kind.
///
/// A chat or channel id outside `1..=9_999_999_999` is assumed to be a marked id
/// passed by mistake and is first un-marked with [`resolve_id`]. With `add_mark = false` the
/// bare id is returned.
#[must_use]
pub fn get_peer_id(kind: PeerKind, id: i64, add_mark: bool) -> i64 {
    match kind {
        PeerKind::User => id,
        PeerKind::Chat | PeerKind::Channel => {
            let bare = if (1..=MAX_BARE_GROUP_ID).contains(&id) {
                id
            } else {
                resolve_id(id).0
            };
            if add_mark {
                marked_id(kind, bare)
            } else {
                bare
            }
        }
    }
}

/// The three marked ids a positive bare id could stand for, lowest first.
///
/// An inexact id lookup checks all three and takes the first match in rowid order, so the lowest
/// marked id wins: channel, then chat, then user.
#[must_use]
pub fn inexact_candidates(bare: i64) -> [i64; 3] {
    [
        get_peer_id(PeerKind::Channel, bare, true),
        get_peer_id(PeerKind::Chat, bare, true),
        get_peer_id(PeerKind::User, bare, true),
    ]
}

/// Normalises a phone number: removes `+`, `(`, `)`, `-` and whitespace, and returns
/// the rest if it is a non-empty run of digits.
#[must_use]
pub fn parse_phone(phone: &str) -> Option<String> {
    let cleaned: String = phone
        .chars()
        .filter(|c| !matches!(c, '+' | '(' | ')' | '-') && !c.is_whitespace())
        .collect();
    (!cleaned.is_empty() && cleaned.bytes().all(|b| b.is_ascii_digit())).then_some(cleaned)
}

/// Result of [`parse_username`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedUsername {
    /// A valid username, lowercased.
    Username(String),
    /// The hash part of an invite link (case preserved).
    Invite(String),
    /// Neither.
    Invalid,
}

/// Parses a username or link: accepts `@name`, `t.me/name`, `telegram.me/name`,
/// `telegram.dog/name` (with optional scheme and `www.`), and invite links
/// (`t.me/+hash`, `t.me/joinchat/hash`, `tg://join?invite=hash`).
#[must_use]
pub fn parse_username(input: &str) -> ParsedUsername {
    let trimmed = input.trim();
    let rest = match strip_link_prefix(trimmed) {
        Some((hash, true)) => return ParsedUsername::Invite(hash.to_owned()),
        Some((rest, false)) => rest.trim_end_matches('/'),
        None => trimmed,
    };
    if is_valid_username(rest) {
        ParsedUsername::Username(rest.to_lowercase())
    } else {
        ParsedUsername::Invalid
    }
}

/// Matches `USERNAME_RE` or `TG_JOIN_RE` at the start of `s`. Returns the remainder and whether
/// the prefix marks an invite link.
fn strip_link_prefix(s: &str) -> Option<(&str, bool)> {
    if let Some(rest) = s.strip_prefix("tg://join?invite=") {
        return Some((rest, true));
    }
    if let Some(rest) = s.strip_prefix('@') {
        return Some((rest, false));
    }
    let mut rest = s;
    if let Some(r) = rest.strip_prefix("https://") {
        rest = r;
    } else if let Some(r) = rest.strip_prefix("http://") {
        rest = r;
    }
    if let Some(r) = rest.strip_prefix("www.") {
        rest = r;
    }
    let host_rest = ["telegram.me/", "telegram.dog/", "t.me/"]
        .iter()
        .find_map(|host| rest.strip_prefix(host))?;
    if let Some(r) = host_rest.strip_prefix('@') {
        return Some((r, false));
    }
    if let Some(r) = host_rest.strip_prefix('+') {
        return Some((r, true));
    }
    if let Some(r) = host_rest.strip_prefix("joinchat/") {
        return Some((r, true));
    }
    Some((host_rest, false))
}

/// `^[a-z](?:(?!__)\w){1,30}[a-z\d]$` with `re.IGNORECASE`.
fn is_valid_username(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    let (Some(first), Some(last)) = (chars.first(), chars.last()) else {
        return false;
    };
    if !(3..=32).contains(&chars.len()) {
        return false;
    }
    if !first.is_ascii_alphabetic() || !last.is_ascii_alphanumeric() {
        return false;
    }
    let middle = chars.get(1..chars.len().saturating_sub(1)).unwrap_or(&[]);
    if !middle.iter().all(|c| c.is_alphanumeric() || *c == '_') {
        return false;
    }
    !s.contains("__")
}

/// Decodes an invite link: returns `(creator user id, chat id, random)` encoded in an
/// invite hash, or `None` if the link does not carry one.
#[must_use]
pub fn resolve_invite_link(link: &str) -> Option<(u32, u32, u64)> {
    let hash = match parse_username(link) {
        ParsedUsername::Invite(hash) => hash,
        _ => link.to_owned(),
    };
    let payload = if (hash.len() == 24 || hash.len() == 32)
        && hash.bytes().next().is_some_and(|b| b.is_ascii_hexdigit())
    {
        decode_hex(&hash)?
    } else {
        decode_telegram_base64(&hash)?
    };
    match payload.len() {
        12 => {
            let chat = u32::from_be_bytes(payload.get(0..4)?.try_into().ok()?);
            let random = u64::from_be_bytes(payload.get(4..12)?.try_into().ok()?);
            Some((0, chat, random))
        }
        16 => {
            let creator = u32::from_be_bytes(payload.get(0..4)?.try_into().ok()?);
            let chat = u32::from_be_bytes(payload.get(4..8)?.try_into().ok()?);
            let random = u64::from_be_bytes(payload.get(8..16)?.try_into().ok()?);
            Some((creator, chat, random))
        }
        _ => None,
    }
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    fn nibble(b: u8) -> Option<u8> {
        char::from(b)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    }
    s.as_bytes()
        .chunks(2)
        .map(|pair| match pair {
            [hi, lo] => Some(nibble(*hi)?.checked_mul(16)?.checked_add(nibble(*lo)?)?),
            _ => None,
        })
        .collect()
}

/// A lenient, non-validating base64 decoder: both alphabets are accepted, characters outside
/// the alphabet are ignored and padding is optional.
pub(crate) fn decode_lenient_base64(s: &str) -> Option<Vec<u8>> {
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &alphabet::URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let normalized: String = s
        .chars()
        .filter_map(|c| match c {
            '+' => Some('-'),
            '/' => Some('_'),
            c if c.is_ascii_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect();
    ENGINE.decode(normalized).ok()
}

/// Decodes the base64 found in Telegram links (see [`decode_lenient_base64`]).
fn decode_telegram_base64(s: &str) -> Option<Vec<u8>> {
    decode_lenient_base64(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_and_resolves() {
        assert_eq!(marked_id(PeerKind::User, 777_000), 777_000);
        assert_eq!(marked_id(PeerKind::Chat, 4_567_890), -4_567_890);
        assert_eq!(
            marked_id(PeerKind::Channel, 1_987_654_321),
            -1_001_987_654_321
        );
        assert_eq!(resolve_id(777_000), (777_000, PeerKind::User));
        assert_eq!(resolve_id(0), (0, PeerKind::User));
        assert_eq!(resolve_id(-4_567_890), (4_567_890, PeerKind::Chat));
        assert_eq!(
            resolve_id(-1_001_987_654_321),
            (1_987_654_321, PeerKind::Channel)
        );
        // The boundary is strict: exactly -1e12 is a chat.
        assert_eq!(
            resolve_id(-1_000_000_000_000),
            (1_000_000_000_000, PeerKind::Chat)
        );
        assert_eq!(resolve_id(-1_000_000_000_001), (1, PeerKind::Channel));
    }

    #[test]
    fn extreme_ids_do_not_panic() {
        let _ = resolve_id(i64::MIN);
        let _ = marked_id(PeerKind::Channel, i64::MAX);
        let _ = marked_id(PeerKind::Chat, i64::MIN);
        let _ = get_peer_id(PeerKind::Channel, i64::MIN, true);
    }

    #[test]
    fn round_trips() {
        for id in [1_i64, 42, 777_000, 9_999_999_999, 1 << 40, (1 << 52) - 1] {
            assert_eq!(
                resolve_id(marked_id(PeerKind::User, id)),
                (id, PeerKind::User)
            );
            assert_eq!(
                resolve_id(marked_id(PeerKind::Channel, id)),
                (id, PeerKind::Channel)
            );
        }
        for id in [1_i64, 42, 4_567_890, 9_999_999_999, 999_999_999_999] {
            assert_eq!(
                resolve_id(marked_id(PeerKind::Chat, id)),
                (id, PeerKind::Chat)
            );
        }
    }

    #[test]
    fn get_peer_id_unmarks_mistaken_input() {
        // A marked channel id passed as PeerChannel(channel_id=...) is un-marked first.
        assert_eq!(
            get_peer_id(PeerKind::Channel, -1_001_987_654_321, true),
            -1_001_987_654_321
        );
        assert_eq!(
            get_peer_id(PeerKind::Channel, -1_001_987_654_321, false),
            1_987_654_321
        );
        assert_eq!(get_peer_id(PeerKind::Chat, -4_567_890, true), -4_567_890);
        assert_eq!(get_peer_id(PeerKind::Chat, 4_567_890, false), 4_567_890);
        assert_eq!(get_peer_id(PeerKind::User, 5, true), 5);
    }

    #[test]
    fn inexact_prefers_channel() {
        assert_eq!(
            inexact_candidates(1_987_654_321),
            [-1_001_987_654_321, -1_987_654_321, 1_987_654_321]
        );
    }

    #[test]
    fn phones() {
        assert_eq!(
            parse_phone("+999 66 123-45-67").as_deref(),
            Some("999661234567")
        );
        assert_eq!(parse_phone("(42) 777").as_deref(), Some("42777"));
        assert_eq!(parse_phone("sample_user"), None);
        assert_eq!(parse_phone("+"), None);
        assert_eq!(parse_phone(""), None);
    }

    #[test]
    fn usernames() {
        let user = |s: &str| ParsedUsername::Username(s.to_owned());
        assert_eq!(parse_username("sample_user"), user("sample_user"));
        assert_eq!(parse_username("@Sample_User"), user("sample_user"));
        assert_eq!(
            parse_username("https://t.me/sample_user"),
            user("sample_user")
        );
        assert_eq!(parse_username("http://www.telegram.me/abc/"), user("abc"));
        assert_eq!(parse_username("t.me/@abc"), user("abc"));
        assert_eq!(parse_username("  telegram.dog/abcd "), user("abcd"));
        assert_eq!(
            parse_username("https://t.me/+AbCdEf"),
            ParsedUsername::Invite("AbCdEf".to_owned())
        );
        assert_eq!(
            parse_username("t.me/joinchat/AbC"),
            ParsedUsername::Invite("AbC".to_owned())
        );
        assert_eq!(
            parse_username("tg://join?invite=XyZ"),
            ParsedUsername::Invite("XyZ".to_owned())
        );
        assert_eq!(parse_username("ab"), ParsedUsername::Invalid);
        assert_eq!(parse_username("a__b"), ParsedUsername::Invalid);
        assert_eq!(parse_username("1abc"), ParsedUsername::Invalid);
        assert_eq!(parse_username("abc_"), ParsedUsername::Invalid);
        assert_eq!(parse_username("Small group"), ParsedUsername::Invalid);
        assert_eq!(parse_username(&"a".repeat(32)), user(&"a".repeat(32)));
        assert_eq!(parse_username(&"a".repeat(33)), ParsedUsername::Invalid);
    }

    #[test]
    fn invite_links() {
        // 16-byte payload: creator 1, chat 2, random 3.
        let mut payload = Vec::new();
        payload.extend_from_slice(&1_u32.to_be_bytes());
        payload.extend_from_slice(&2_u32.to_be_bytes());
        payload.extend_from_slice(&3_u64.to_be_bytes());
        let hash = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload);
        assert_eq!(
            resolve_invite_link(&format!("https://t.me/joinchat/{hash}")),
            Some((1, 2, 3))
        );
        let hex_hash = hex::encode(&payload);
        assert_eq!(resolve_invite_link(&hex_hash), Some((1, 2, 3)));
        // 12-byte payload: no creator.
        let short = &payload[4..];
        let hash = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(short);
        assert_eq!(
            resolve_invite_link(&format!("t.me/+{hash}")),
            Some((0, 2, 3))
        );
        assert_eq!(resolve_invite_link("Small group"), None);
        assert_eq!(resolve_invite_link(""), None);
    }
}
