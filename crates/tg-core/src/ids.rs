//! Marked peer IDs and the entity facts the policy and formatting layers need.
//!
//! Tools accept and return Telegram's "marked" IDs (the Bot API form): a user is `id`, a basic
//! group `-id` and a channel or supergroup `-1000000000000 - id`. The three namespaces overlap,
//! so a bare number is never widened from one kind to another.

use std::fmt;

/// Offset of the channel namespace in marked IDs.
pub const CHANNEL_MARK: i64 = 1_000_000_000_000;

/// The kind of a Telegram entity, as far as the shared helpers care.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum EntityKind {
    /// `User`.
    #[default]
    User,
    /// `UserEmpty`.
    UserEmpty,
    /// `Chat` (basic group).
    Chat,
    /// `ChatForbidden`.
    ChatForbidden,
    /// `ChatEmpty`.
    ChatEmpty,
    /// `Channel` (broadcast channel or supergroup).
    Channel {
        /// `megagroup` flag (supergroup).
        megagroup: bool,
        /// `broadcast` flag (broadcast channel).
        broadcast: bool,
    },
    /// `ChannelForbidden`.
    ChannelForbidden,
}

impl EntityKind {
    /// The TL constructor name.
    #[must_use]
    pub fn class_name(&self) -> &'static str {
        match self {
            Self::User => "User",
            Self::UserEmpty => "UserEmpty",
            Self::Chat => "Chat",
            Self::ChatForbidden => "ChatForbidden",
            Self::ChatEmpty => "ChatEmpty",
            Self::Channel { .. } => "Channel",
            Self::ChannelForbidden => "ChannelForbidden",
        }
    }

    /// Whether the TL object carries a `title` field (chats and channels, forbidden or not).
    #[must_use]
    pub fn has_title(&self) -> bool {
        matches!(
            self,
            Self::Chat | Self::ChatForbidden | Self::Channel { .. } | Self::ChannelForbidden
        )
    }
}

/// The parts of a user, chat or channel that formatting and access checks read.
///
/// Tools build this from the TL object. `username` is the primary (editable) username from the
/// object's `username` field: it is `None` when the peer only has collectible usernames,
/// and always `None` for basic groups, which have no username field.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entity {
    /// Kind of entity.
    pub kind: EntityKind,
    /// Bare (unmarked) ID.
    pub id: i64,
    /// `title` for chats and channels.
    pub title: Option<String>,
    /// `first_name` for users.
    pub first_name: Option<String>,
    /// `last_name` for users.
    pub last_name: Option<String>,
    /// Primary username, without `@`.
    pub username: Option<String>,
    /// Phone number for users, without `+`.
    pub phone: Option<String>,
    /// `deleted` flag for users.
    pub deleted: bool,
}

impl Entity {
    /// A user with the given names.
    #[must_use]
    pub fn user(id: i64, first_name: Option<&str>, last_name: Option<&str>) -> Self {
        Self {
            kind: EntityKind::User,
            id,
            first_name: first_name.map(str::to_owned),
            last_name: last_name.map(str::to_owned),
            ..Self::default()
        }
    }

    /// A basic group.
    #[must_use]
    pub fn chat(id: i64, title: &str) -> Self {
        Self {
            kind: EntityKind::Chat,
            id,
            title: Some(title.to_owned()),
            ..Self::default()
        }
    }

    /// A channel or supergroup.
    #[must_use]
    pub fn channel(id: i64, title: &str, megagroup: bool) -> Self {
        Self {
            kind: EntityKind::Channel {
                megagroup,
                broadcast: !megagroup,
            },
            id,
            title: Some(title.to_owned()),
            ..Self::default()
        }
    }

    /// Sets the username.
    #[must_use]
    pub fn with_username(mut self, username: &str) -> Self {
        self.username = Some(username.to_owned());
        self
    }

    /// The marked ID, see [`marked_id`].
    #[must_use]
    pub fn marked_id(&self) -> i64 {
        marked_id(&self.kind, self.id)
    }

    /// The display type, see [`entity_type`].
    #[must_use]
    pub fn entity_type(&self) -> &'static str {
        entity_type(&self.kind)
    }

    /// The filter type, see [`filter_type`].
    #[must_use]
    pub fn filter_type(&self) -> Option<&'static str> {
        filter_type(self.entity_type())
    }
}

/// The marked ID: channels (also forbidden) `-1000000000000 - id`, basic groups (also
/// forbidden) `-id`, anything else `id`.
#[must_use]
pub fn marked_id(kind: &EntityKind, id: i64) -> i64 {
    match kind {
        EntityKind::Channel { .. } | EntityKind::ChannelForbidden => {
            (-CHANNEL_MARK).saturating_sub(id)
        }
        EntityKind::Chat | EntityKind::ChatForbidden => id.saturating_neg(),
        _ => id,
    }
}

/// The display type: `User`, `Group (Basic)`, `Supergroup`, `Channel`, `Group`, or the
/// constructor name for anything else.
#[must_use]
pub fn entity_type(kind: &EntityKind) -> &'static str {
    match kind {
        EntityKind::User => "User",
        EntityKind::Chat => "Group (Basic)",
        EntityKind::Channel {
            megagroup: true, ..
        } => "Supergroup",
        EntityKind::Channel {
            broadcast: true, ..
        } => "Channel",
        EntityKind::Channel { .. } => "Group",
        other => other.class_name(),
    }
}

/// The `user`/`group`/`channel` filter for a display type from [`entity_type`].
#[must_use]
pub fn filter_type(entity_type: &str) -> Option<&'static str> {
    match entity_type {
        "User" => Some("user"),
        "Group (Basic)" | "Group" | "Supergroup" => Some("group"),
        "Channel" => Some("channel"),
        _ => None,
    }
}

/// For a bare positive ID, the channel and basic-group forms to
/// try after the plain lookup failed (channel first).
#[must_use]
pub fn marked_id_candidates(id: i64) -> Vec<i64> {
    if id <= 0 {
        return Vec::new();
    }
    vec![(-CHANNEL_MARK).saturating_sub(id), -id]
}

/// Which namespace a marked ID belongs to, the inverse of [`marked_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerId {
    /// A user ID.
    User(i64),
    /// A basic group ID.
    Chat(i64),
    /// A channel or supergroup ID.
    Channel(i64),
}

impl PeerId {
    /// Splits a marked ID.
    #[must_use]
    pub fn from_marked(marked: i64) -> Self {
        if marked >= 0 {
            Self::User(marked)
        } else if marked >= -CHANNEL_MARK {
            // Only magnitudes above 1e12 are channels.
            Self::Chat(marked.saturating_neg())
        } else {
            Self::Channel(marked.saturating_neg().saturating_sub(CHANNEL_MARK))
        }
    }

    /// The marked form.
    #[must_use]
    pub fn marked(self) -> i64 {
        match self {
            Self::User(id) => id,
            Self::Chat(id) => id.saturating_neg(),
            Self::Channel(id) => (-CHANNEL_MARK).saturating_sub(id),
        }
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.marked())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marked_ids() {
        assert_eq!(Entity::user(5, Some("a"), None).marked_id(), 5);
        assert_eq!(Entity::chat(4567, "g").marked_id(), -4567);
        assert_eq!(
            Entity::channel(123, "c", false).marked_id(),
            -1_000_000_000_123
        );
        assert_eq!(marked_id(&EntityKind::ChatForbidden, 7), -7);
        assert_eq!(
            marked_id(&EntityKind::ChannelForbidden, 7),
            -1_000_000_000_007
        );
        assert_eq!(marked_id(&EntityKind::UserEmpty, 7), 7);
        assert_eq!(marked_id_candidates(123), [-1_000_000_000_123, -123]);
        assert_eq!(marked_id_candidates(0), Vec::<i64>::new());
        assert_eq!(marked_id_candidates(-5), Vec::<i64>::new());
    }

    #[test]
    fn entity_types() {
        assert_eq!(Entity::user(1, None, None).entity_type(), "User");
        assert_eq!(Entity::chat(1, "x").entity_type(), "Group (Basic)");
        assert_eq!(Entity::channel(1, "x", true).entity_type(), "Supergroup");
        assert_eq!(Entity::channel(1, "x", false).entity_type(), "Channel");
        let plain = EntityKind::Channel {
            megagroup: false,
            broadcast: false,
        };
        assert_eq!(entity_type(&plain), "Group");
        assert_eq!(entity_type(&EntityKind::ChatForbidden), "ChatForbidden");
        assert_eq!(filter_type("User"), Some("user"));
        assert_eq!(filter_type("Group"), Some("group"));
        assert_eq!(filter_type("Supergroup"), Some("group"));
        assert_eq!(filter_type("Group (Basic)"), Some("group"));
        assert_eq!(filter_type("Channel"), Some("channel"));
        assert_eq!(filter_type("ChatForbidden"), None);
        assert_eq!(
            Entity::channel(1, "x", false).filter_type(),
            Some("channel")
        );
        assert!(EntityKind::ChannelForbidden.has_title());
        assert!(!EntityKind::User.has_title());
    }

    #[test]
    fn peer_ids() {
        for marked in [
            5,
            -4567,
            -1_000_000_000_123,
            0,
            -999_999_999_999,
            -1_000_000_000_000,
        ] {
            assert_eq!(PeerId::from_marked(marked).marked(), marked);
        }
        assert_eq!(
            PeerId::from_marked(-1_000_000_000_123),
            PeerId::Channel(123)
        );
        assert_eq!(
            PeerId::from_marked(-999_999_999_999),
            PeerId::Chat(999_999_999_999)
        );
        assert_eq!(PeerId::Chat(5).to_string(), "-5");
        assert_eq!(
            PeerId::from_marked(-1_000_000_000_000),
            PeerId::Chat(1_000_000_000_000)
        );
    }
}
