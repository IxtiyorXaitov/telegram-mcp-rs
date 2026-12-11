//! Normalises every `Updates` constructor into one shape.

use tl_api::{enums, types};

/// One update as the message box sees it. The short forms are kept as they are; expanding them
/// into full messages needs the logged-in user id and happens when events are built.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// A regular update.
    Update(enums::Update),
    /// `updateShortMessage` (private chat).
    ShortMessage(Box<types::UpdateShortMessage>),
    /// `updateShortChatMessage` (basic group).
    ShortChatMessage(Box<types::UpdateShortChatMessage>),
    /// `updateShortSentMessage` (only as an RPC result).
    ShortSentMessage(Box<types::UpdateShortSentMessage>),
}

/// Any `Updates` object, flattened.
#[derive(Debug, Clone, PartialEq)]
pub struct Combined {
    /// The updates.
    pub updates: Vec<Item>,
    /// Users mentioned.
    pub users: Vec<enums::User>,
    /// Chats mentioned.
    pub chats: Vec<enums::Chat>,
    /// `None` for `updatesTooLong`; `Some(0)` leaves the stored date alone.
    pub date: Option<i32>,
    /// First seq covered (0 if seq does not matter).
    pub seq_start: i32,
    /// Last seq covered (0 if seq does not matter).
    pub seq: i32,
    /// The object came back as the result of our own request: track pts but do not dispatch.
    pub self_outgoing: bool,
}

/// Flattens an `Updates` object.
#[must_use]
pub fn adapt(updates: enums::Updates, self_outgoing: bool) -> Combined {
    let empty = |updates: Vec<Item>, date: i32| Combined {
        updates,
        users: Vec::new(),
        chats: Vec::new(),
        date: Some(date),
        seq_start: 0,
        seq: 0,
        self_outgoing,
    };
    match updates {
        enums::Updates::UpdateShortMessage(u) => {
            let date = u.date;
            empty(vec![Item::ShortMessage(u)], date)
        }
        enums::Updates::UpdateShortChatMessage(u) => {
            let date = u.date;
            empty(vec![Item::ShortChatMessage(u)], date)
        }
        enums::Updates::UpdateShortSentMessage(u) => {
            let date = u.date;
            empty(vec![Item::ShortSentMessage(u)], date)
        }
        enums::Updates::UpdateShort(u) => {
            let u = *u;
            empty(vec![Item::Update(u.update)], u.date)
        }
        enums::Updates::Combined(u) => {
            let u = *u;
            Combined {
                updates: u.updates.into_iter().map(Item::Update).collect(),
                users: u.users,
                chats: u.chats,
                date: Some(u.date),
                seq_start: u.seq_start,
                seq: u.seq,
                self_outgoing,
            }
        }
        enums::Updates::Updates(u) => {
            let u = *u;
            Combined {
                updates: u.updates.into_iter().map(Item::Update).collect(),
                users: u.users,
                chats: u.chats,
                date: Some(u.date),
                seq_start: u.seq,
                seq: u.seq,
                self_outgoing,
            }
        }
        _ => Combined {
            updates: Vec::new(),
            users: Vec::new(),
            chats: Vec::new(),
            date: None,
            seq_start: 0,
            seq: 0,
            self_outgoing,
        },
    }
}

/// Converts `messages.affectedHistory` / `affectedMessages` style results into an update so the
/// pts they consume is accounted for.
#[must_use]
pub fn affected(pts: i32, pts_count: i32) -> Combined {
    Combined {
        updates: vec![Item::Update(enums::Update::DeleteMessages(Box::new(
            types::UpdateDeleteMessages {
                messages: Vec::new(),
                pts,
                pts_count,
            },
        )))],
        users: Vec::new(),
        chats: Vec::new(),
        date: Some(0),
        seq_start: 0,
        seq: 0,
        self_outgoing: true,
    }
}
