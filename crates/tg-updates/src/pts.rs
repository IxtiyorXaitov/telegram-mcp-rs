//! Which sequence an update belongs to.

use tl_api::enums::{self, Update as U};

use crate::adapt::Item;

/// A pts sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Entry {
    /// Common pts: private chats and basic groups.
    Account,
    /// qts: secret chats and bot-only updates.
    Secret,
    /// One channel's pts (bare channel id).
    Channel(i64),
}

/// Position of an update in its sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtsInfo {
    /// Sequence.
    pub entry: Entry,
    /// Sequence value after the update.
    pub pts: i32,
    /// How many values the update advances the sequence by.
    pub count: i32,
}

fn message_channel(m: &enums::Message) -> Option<i64> {
    let peer = match m {
        enums::Message::Message(m) => Some(&m.peer_id),
        enums::Message::Service(m) => Some(&m.peer_id),
        enums::Message::Empty(m) => m.peer_id.as_ref(),
        _ => None,
    }?;
    match peer {
        enums::Peer::Channel(c) => Some(c.channel_id),
        _ => None,
    }
}

const fn info(entry: Entry, pts: i32, count: i32) -> Option<PtsInfo> {
    if pts == 0 {
        None
    } else {
        Some(PtsInfo { entry, pts, count })
    }
}

const fn qts(value: i32) -> Option<PtsInfo> {
    info(Entry::Secret, value, 1)
}

impl PtsInfo {
    /// The sequence an update belongs to; `None` for updates that may be applied in any order
    /// (including those with pts 0, which come from a difference).
    #[must_use]
    pub fn of(item: &Item) -> Option<Self> {
        match item {
            Item::Update(u) => Self::of_update(u),
            Item::ShortMessage(u) => info(Entry::Account, u.pts, u.pts_count),
            Item::ShortChatMessage(u) => info(Entry::Account, u.pts, u.pts_count),
            Item::ShortSentMessage(u) => info(Entry::Account, u.pts, u.pts_count),
        }
    }

    /// [`Self::of`] for a plain update.
    #[must_use]
    pub fn of_update(u: &enums::Update) -> Option<Self> {
        use Entry::{Account, Channel};
        match u {
            U::NewMessage(u) => info(Account, u.pts, u.pts_count),
            U::DeleteMessages(u) => info(Account, u.pts, u.pts_count),
            U::ReadHistoryInbox(u) => info(Account, u.pts, u.pts_count),
            U::ReadHistoryOutbox(u) => info(Account, u.pts, u.pts_count),
            U::WebPage(u) => info(Account, u.pts, u.pts_count),
            U::ReadMessagesContents(u) => info(Account, u.pts, u.pts_count),
            U::EditMessage(u) => info(Account, u.pts, u.pts_count),
            U::FolderPeers(u) => info(Account, u.pts, u.pts_count),
            U::PinnedMessages(u) => info(Account, u.pts, u.pts_count),
            U::MessageWidgetData(u) => info(Account, u.pts, u.pts_count),
            U::NewChannelMessage(u) => {
                info(Channel(message_channel(&u.message)?), u.pts, u.pts_count)
            }
            U::EditChannelMessage(u) => {
                info(Channel(message_channel(&u.message)?), u.pts, u.pts_count)
            }
            U::DeleteChannelMessages(u) => info(Channel(u.channel_id), u.pts, u.pts_count),
            U::ChannelWebPage(u) => info(Channel(u.channel_id), u.pts, u.pts_count),
            U::PinnedChannelMessages(u) => info(Channel(u.channel_id), u.pts, u.pts_count),
            U::ReadChannelInbox(u) => info(Channel(u.channel_id), u.pts, 0),
            U::NewEncryptedMessage(u) => qts(u.qts),
            U::MessagePollVote(u) => qts(u.qts),
            U::ChatParticipant(u) => qts(u.qts),
            U::ChannelParticipant(u) => qts(u.qts),
            U::BotStopped(u) => qts(u.qts),
            U::BotChatInviteRequester(u) => qts(u.qts),
            U::BotChatBoost(u) => qts(u.qts),
            U::BotMessageReaction(u) => qts(u.qts),
            U::BotMessageReactions(u) => qts(u.qts),
            U::BotBusinessConnect(u) => qts(u.qts),
            U::BotNewBusinessMessage(u) => qts(u.qts),
            U::BotEditBusinessMessage(u) => qts(u.qts),
            U::BotDeleteBusinessMessage(u) => qts(u.qts),
            U::BotPurchasedPaidMedia(u) => qts(u.qts),
            U::ManagedBot(u) => qts(u.qts),
            U::BotGuestChatQuery(u) => qts(u.qts),
            U::BotStarsSubscription(u) => qts(u.qts),
            U::BotSubscriptionExpire(u) => qts(u.qts),
            _ => None,
        }
    }
}
