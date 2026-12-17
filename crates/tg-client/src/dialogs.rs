//! Dialog list paging ([`Client::iter_dialogs`]) and the [`Dialog`] view.

use std::collections::{HashMap, HashSet, VecDeque};

use tl_api::{enums, functions, types};

use crate::client::{Client, Network};
use crate::entity::{Entity, ResolveError};
use crate::messages::{MAX_CHUNK_SIZE, Message, entity_map, marked_peer_id};
use crate::store::SessionStore;

/// Display name: "first last" for users (either part may be missing), the title for chats.
#[must_use]
pub fn display_name(e: &Entity) -> String {
    match e {
        Entity::User(u) => {
            match (
                u.first_name.as_deref().filter(|s| !s.is_empty()),
                u.last_name.as_deref().filter(|s| !s.is_empty()),
            ) {
                (Some(f), Some(l)) => format!("{f} {l}"),
                (Some(n), None) | (None, Some(n)) => n.to_owned(),
                (None, None) => String::new(),
            }
        }
        Entity::Chat(enums::Chat::Chat(c)) => c.title.clone(),
        Entity::Chat(enums::Chat::Forbidden(c)) => c.title.clone(),
        Entity::Chat(enums::Chat::Channel(c)) => c.title.clone(),
        Entity::Chat(enums::Chat::ChannelForbidden(c)) => c.title.clone(),
        Entity::Chat(_) => String::new(),
    }
}

/// One entry of the chat list.
#[derive(Debug, Clone, PartialEq)]
pub struct Dialog {
    /// The raw dialog.
    pub raw: types::Dialog,
    /// The user, chat or channel.
    pub entity: Entity,
    /// Top message, if it came with the page.
    pub message: Option<Message>,
}

impl Dialog {
    /// Marked id of the chat.
    #[must_use]
    pub fn id(&self) -> i64 {
        self.entity.marked_id().unwrap_or(0)
    }

    /// `dialog.name` (`get_display_name`).
    #[must_use]
    pub fn name(&self) -> String {
        display_name(&self.entity)
    }

    /// Date of the top message.
    #[must_use]
    pub fn date(&self) -> Option<i32> {
        self.message.as_ref().map(Message::date)
    }

    /// `dialog.unread_count`.
    #[must_use]
    pub fn unread_count(&self) -> i32 {
        self.raw.unread_count
    }

    /// `dialog.archived` (`folder_id is not None`).
    #[must_use]
    pub fn archived(&self) -> bool {
        self.raw.folder_id.is_some()
    }

    /// `dialog.pinned`.
    #[must_use]
    pub fn pinned(&self) -> bool {
        self.raw.pinned
    }

    /// `dialog.is_user`.
    #[must_use]
    pub fn is_user(&self) -> bool {
        matches!(self.entity, Entity::User(_))
    }

    /// `dialog.is_group`: basic groups and megagroups.
    #[must_use]
    pub fn is_group(&self) -> bool {
        match &self.entity {
            Entity::Chat(enums::Chat::Chat(_) | enums::Chat::Forbidden(_)) => true,
            Entity::Chat(enums::Chat::Channel(c)) => c.megagroup,
            _ => false,
        }
    }

    /// `dialog.is_channel`: any channel, megagroups included.
    #[must_use]
    pub fn is_channel(&self) -> bool {
        matches!(self.entity, Entity::Chat(enums::Chat::Channel(_)))
    }
}

/// Arguments of `iter_dialogs`.
#[derive(Debug, Clone, Default)]
pub struct DialogParams {
    /// `None` means every dialog.
    pub limit: Option<i64>,
    /// `offset_date` (unix seconds).
    pub offset_date: Option<i32>,
    /// `offset_id`.
    pub offset_id: i32,
    /// `ignore_pinned`.
    pub ignore_pinned: bool,
    /// `ignore_migrated`.
    pub ignore_migrated: bool,
    /// `folder`; `archived` maps to 1 / 0.
    pub folder: Option<i32>,
}

impl DialogParams {
    /// Archived dialogs only (`folder = 1`) or non-archived only (`folder = 0`).
    #[must_use]
    pub fn archived(mut self, archived: bool) -> Self {
        self.folder = Some(i32::from(archived));
        self
    }
}

/// Paging state of `iter_dialogs`.
pub struct DialogsIter<'c, N> {
    client: &'c Client<N, SessionStore>,
    req: functions::messages::GetDialogs,
    offset_date: Option<i32>,
    ignore_migrated: bool,
    seen: HashSet<i64>,
    left: i64,
    buffer: VecDeque<Dialog>,
    done: bool,
    /// `count` of the last answer.
    pub total: Option<i32>,
}

impl<N> std::fmt::Debug for DialogsIter<'_, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialogsIter")
            .field("left", &self.left)
            .finish_non_exhaustive()
    }
}

/// Top messages are keyed by (channel id or none, message id).
fn message_key(peer: &enums::Peer, id: i32) -> (Option<i64>, i32) {
    match peer {
        enums::Peer::Channel(c) => (Some(c.channel_id), id),
        _ => (None, id),
    }
}

impl<N: Network> Client<N, SessionStore> {
    /// Pages through the dialog list.
    ///
    /// # Errors
    /// Request failures (for `limit = 0`, which only counts).
    pub async fn iter_dialogs(&self, p: DialogParams) -> Result<DialogsIter<'_, N>, ResolveError> {
        let limit = p.limit.map_or(i64::MAX, |l| l.max(0));
        let mut it = DialogsIter {
            client: self,
            req: functions::messages::GetDialogs {
                exclude_pinned: p.ignore_pinned,
                folder_id: p.folder,
                offset_date: p.offset_date.unwrap_or(0),
                offset_id: p.offset_id,
                offset_peer: enums::InputPeer::Empty,
                limit: 1,
                hash: 0,
            },
            offset_date: p.offset_date,
            ignore_migrated: p.ignore_migrated,
            seen: HashSet::new(),
            left: limit,
            buffer: VecDeque::new(),
            done: false,
            total: None,
        };
        if limit == 0 {
            let r = self.invoke(&it.req).await?;
            it.total = Some(match r {
                enums::messages::Dialogs::Slice(s) => s.count,
                enums::messages::Dialogs::Dialogs(d) => {
                    i32::try_from(d.dialogs.len()).unwrap_or(i32::MAX)
                }
                enums::messages::Dialogs::NotModified(n) => n.count,
                _ => 0,
            });
            it.done = true;
        }
        Ok(it)
    }
}

impl<N: Network> DialogsIter<'_, N> {
    async fn load_next_chunk(&mut self) -> Result<bool, ResolveError> {
        self.req.limit =
            i32::try_from(self.left.min(i64::from(MAX_CHUNK_SIZE))).unwrap_or(MAX_CHUNK_SIZE);
        let r = self.client.invoke(&self.req).await?;
        let (dialogs, messages, users, chats, count, slice) = match r {
            enums::messages::Dialogs::Dialogs(d) => {
                let d = *d;
                (d.dialogs, d.messages, d.users, d.chats, None, false)
            }
            enums::messages::Dialogs::Slice(d) => {
                let d = *d;
                (d.dialogs, d.messages, d.users, d.chats, Some(d.count), true)
            }
            _ => return Ok(true),
        };
        self.total =
            Some(count.unwrap_or_else(|| i32::try_from(dialogs.len()).unwrap_or(i32::MAX)));
        let entities = entity_map(&users, &chats);
        let mut by_key: HashMap<(Option<i64>, i32), Message> = HashMap::new();
        for raw in messages {
            let m = Message::new(raw, &entities, None);
            if let Some(peer) = m.peer() {
                by_key.insert(message_key(peer, m.id()), m);
            }
        }
        let page_len = dialogs.len();
        let mut last_message: Option<(i32, i32)> = None;
        for d in &dialogs {
            if let enums::Dialog::Dialog(d) = d
                && let Some(m) = by_key.get(&message_key(&d.peer, d.top_message))
            {
                last_message = Some((m.id(), m.date()));
            }
        }
        for d in dialogs {
            let enums::Dialog::Dialog(d) = d else {
                continue;
            };
            let message = by_key.get(&message_key(&d.peer, d.top_message)).cloned();
            if let Some(limit_date) = self.offset_date
                && message.as_ref().is_none_or(|m| m.date() > limit_date)
            {
                continue;
            }
            let Some(peer_id) = marked_peer_id(&d.peer) else {
                continue;
            };
            if !self.seen.insert(peer_id) {
                continue;
            }
            let Some(entity) = entities.get(&peer_id).cloned() else {
                continue;
            };
            let migrated = matches!(
                &entity,
                Entity::Chat(enums::Chat::Chat(c)) if c.migrated_to.is_some()
            );
            if !self.ignore_migrated || !migrated {
                self.buffer.push_back(Dialog {
                    raw: *d,
                    entity,
                    message,
                });
            }
        }
        if self.buffer.is_empty()
            || page_len < usize::try_from(self.req.limit).unwrap_or(0)
            || !slice
        {
            return Ok(true);
        }
        self.req.exclude_pinned = true;
        self.req.offset_id = last_message.map_or(0, |m| m.0);
        self.req.offset_date = last_message.map_or(0, |m| m.1);
        self.req.offset_peer = self
            .buffer
            .back()
            .and_then(|d| d.entity.input_peer())
            .unwrap_or(enums::InputPeer::Empty);
        Ok(false)
    }

    /// The next dialog.
    ///
    /// # Errors
    /// Request failures.
    pub async fn next(&mut self) -> Result<Option<Dialog>, ResolveError> {
        if self.left <= 0 {
            return Ok(None);
        }
        if self.buffer.is_empty() {
            if self.done {
                return Ok(None);
            }
            if self.load_next_chunk().await? {
                self.done = true;
                self.left = i64::try_from(self.buffer.len()).unwrap_or(i64::MAX);
            }
        }
        let Some(d) = self.buffer.pop_front() else {
            return Ok(None);
        };
        self.left = self.left.saturating_sub(1);
        Ok(Some(d))
    }

    /// Collects everything that is left.
    ///
    /// # Errors
    /// Request failures.
    pub async fn collect(mut self) -> Result<Vec<Dialog>, ResolveError> {
        let mut out = Vec::new();
        while let Some(d) = self.next().await? {
            out.push(d);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::arithmetic_side_effects
    )]

    use tl_api::runtime::{Identifiable, Serializable};

    use super::*;
    use crate::testkit::{Reply, message, raw_client as client};

    fn chat(id: i64) -> enums::Chat {
        enums::Chat::Chat(Box::new(types::Chat {
            creator: false,
            kicked: false,
            left: false,
            deactivated: false,
            call_active: false,
            call_not_empty: false,
            noforwards: false,
            id,
            title: format!("Group {id}"),
            photo: enums::ChatPhoto::Empty,
            participants_count: 1,
            date: 0,
            version: 1,
            migrated_to: None,
            admin_rights: None,
            default_banned_rights: None,
        }))
    }

    fn dialog(id: i64) -> enums::Dialog {
        enums::Dialog::Dialog(Box::new(types::Dialog {
            pinned: false,
            unread_mark: false,
            view_forum_as_messages: false,
            spam: false,
            peer: enums::Peer::Chat(Box::new(types::PeerChat { chat_id: id })),
            top_message: id as i32,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 2,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            notify_settings: enums::PeerNotifySettings::PeerNotifySettings(Box::new(
                types::PeerNotifySettings {
                    show_previews: None,
                    silent: None,
                    mute_until: None,
                    ios_sound: None,
                    android_sound: None,
                    other_sound: None,
                    stories_muted: None,
                    stories_hide_sender: None,
                    stories_ios_sound: None,
                    stories_android_sound: None,
                    stories_other_sound: None,
                },
            )),
            pts: None,
            draft: None,
            folder_id: None,
            ttl_period: None,
        }))
    }

    fn i32_at(b: &[u8], at: usize) -> i32 {
        i32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// 130 basic groups, ids 1000..1130, newest (highest) first; offset by top message id.
    fn server(body: &[u8]) -> Reply {
        assert_eq!(
            body[..4],
            functions::messages::GetDialogs::CONSTRUCTOR_ID.to_le_bytes()
        );
        let flags = i32_at(body, 4);
        let at = if flags & 2 != 0 { 12 } else { 8 };
        let offset_id = i32_at(body, at + 4);
        // offset_peer: inputPeerEmpty (4 bytes) or inputPeerChat (12 bytes)
        let peer_len = if i32_at(body, at + 8) as u32 == 0x7f3b_18ea {
            4
        } else {
            12
        };
        let limit = i32_at(body, at + 8 + peer_len) as usize;
        let all: Vec<i64> = (1000..1130).rev().collect();
        let ids: Vec<i64> = all
            .into_iter()
            .filter(|&id| offset_id == 0 || (id as i32) < offset_id)
            .take(limit)
            .collect();
        let answer = enums::messages::Dialogs::Slice(Box::new(types::messages::DialogsSlice {
            count: 130,
            topics: None,
            dialogs: ids.iter().map(|&id| dialog(id)).collect(),
            messages: ids
                .iter()
                .map(|&id| {
                    message(
                        id as i32,
                        enums::Peer::Chat(Box::new(types::PeerChat { chat_id: id })),
                    )
                })
                .collect(),
            chats: ids.iter().map(|&id| chat(id)).collect(),
            users: Vec::new(),
        }));
        Reply::Ok(answer.to_bytes())
    }

    #[tokio::test]
    async fn pages_through_every_dialog() {
        let (c, log) = client(server).await;
        let all = c
            .iter_dialogs(DialogParams::default())
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(all.len(), 130);
        assert_eq!(all[0].id(), -1129);
        assert_eq!(all[0].name(), "Group 1129");
        assert!(all[0].is_group() && !all[0].is_channel() && !all[0].archived());
        assert_eq!(all[129].id(), -1000);
        let log = log.lock().unwrap();
        let pages: Vec<&Vec<u8>> = log
            .iter()
            .filter(|b| b[..4] == functions::messages::GetDialogs::CONSTRUCTOR_ID.to_le_bytes())
            .collect();
        assert_eq!(pages.len(), 2);
        // The second page excludes pinned dialogs and continues from the last top message.
        assert_eq!(i32_at(pages[1], 4) & 1, 1);
        assert_eq!(i32_at(pages[1], 12), 1030);
        // The peers were cached for later requests.
        assert!(
            c.store()
                .session()
                .peer(tg_session::PeerKind::Chat, 1001)
                .is_some()
        );
    }

    #[tokio::test]
    async fn limit_and_count() {
        let (c, _) = client(server).await;
        let some = c
            .iter_dialogs(DialogParams {
                limit: Some(3),
                ..DialogParams::default()
            })
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(some.len(), 3);
        let it = c
            .iter_dialogs(DialogParams {
                limit: Some(0),
                ..DialogParams::default()
            })
            .await
            .unwrap();
        assert_eq!(it.total, Some(130));
    }
}
