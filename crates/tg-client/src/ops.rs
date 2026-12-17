//! Sending and changing messages: `send_message`, `edit_message`, `delete_messages`,
//! `forward_messages`, `pin_message` / `unpin_message` and `send_read_acknowledge`.

use std::collections::HashMap;

use tl_api::{enums, functions, types};

use crate::client::{Client, Network};
use crate::entity::{PeerRef, ResolveError, input_channel_of};
use crate::messages::{Message, entity_map};
use crate::store::SessionStore;

/// A random 64-bit id from the OS generator, for `random_id`, file ids and the like.
#[must_use]
pub fn random_id() -> i64 {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        tracing::error!("OS random number generator failed");
        std::process::abort();
    }
    i64::from_le_bytes(b)
}

/// Options of `send_message`.
#[derive(Debug, Clone)]
pub struct SendOptions {
    /// Formatting entities (already parsed).
    pub entities: Vec<enums::MessageEntity>,
    /// `reply_to` message id (also used for forum topics).
    pub reply_to: Option<i32>,
    /// `silent`.
    pub silent: bool,
    /// `schedule` (unix seconds).
    pub schedule: Option<i32>,
    /// `link_preview` (default: true).
    pub link_preview: bool,
    /// `noforwards`: forbid forwarding and saving the message.
    pub noforwards: bool,
    /// `send_as`: the identity to post as.
    pub send_as: Option<enums::InputPeer>,
}

impl Default for SendOptions {
    fn default() -> Self {
        Self {
            entities: Vec::new(),
            reply_to: None,
            silent: false,
            schedule: None,
            link_preview: true,
            noforwards: false,
            send_as: None,
        }
    }
}

fn reply_to(id: Option<i32>) -> Option<enums::InputReplyTo> {
    id.map(|reply_to_msg_id| {
        enums::InputReplyTo::Message(Box::new(types::InputReplyToMessage {
            reply_to_msg_id,
            top_msg_id: None,
            reply_to_peer_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
            quote_rich: None,
        }))
    })
}

fn input_peer_to_peer(p: &enums::InputPeer, self_id: Option<i64>) -> Option<enums::Peer> {
    Some(match p {
        enums::InputPeer::User(u) => {
            enums::Peer::User(Box::new(types::PeerUser { user_id: u.user_id }))
        }
        enums::InputPeer::InputPeerSelf => {
            enums::Peer::User(Box::new(types::PeerUser { user_id: self_id? }))
        }
        enums::InputPeer::Chat(c) => {
            enums::Peer::Chat(Box::new(types::PeerChat { chat_id: c.chat_id }))
        }
        enums::InputPeer::Channel(c) => enums::Peer::Channel(Box::new(types::PeerChannel {
            channel_id: c.channel_id,
        })),
        _ => return None,
    })
}

/// What [`response_messages`] should look for.
enum Wanted<'a> {
    Random(&'a [i64]),
    Edited(i32),
}

/// Maps the answer back to the sent or edited messages.
fn response_messages(
    result: &enums::Updates,
    input_chat: &enums::InputPeer,
    wanted: &Wanted<'_>,
) -> Vec<Option<Message>> {
    let (updates, entities): (&[enums::Update], HashMap<i64, crate::entity::Entity>) = match result
    {
        enums::Updates::UpdateShort(u) => (std::slice::from_ref(&u.update), HashMap::new()),
        enums::Updates::Updates(u) => (&u.updates, entity_map(&u.users, &u.chats)),
        enums::Updates::Combined(u) => (&u.updates, entity_map(&u.users, &u.chats)),
        _ => return Vec::new(),
    };
    let mut random_to_id = HashMap::new();
    let mut by_id: HashMap<i32, Message> = HashMap::new();
    let make = |m: &enums::Message| Message::new(m.clone(), &entities, Some(input_chat.clone()));
    for u in updates {
        match u {
            enums::Update::MessageID(u) => {
                random_to_id.insert(u.random_id, u.id);
            }
            enums::Update::NewMessage(u) => {
                let m = make(&u.message);
                by_id.insert(m.id(), m);
            }
            enums::Update::NewChannelMessage(u) => {
                let m = make(&u.message);
                by_id.insert(m.id(), m);
            }
            enums::Update::NewScheduledMessage(u) => {
                let m = make(&u.message);
                by_id.insert(m.id(), m);
            }
            enums::Update::EditMessage(u) => {
                if let Wanted::Edited(id) = wanted
                    && !matches!(input_chat, enums::InputPeer::Channel(_))
                {
                    let m = make(&u.message);
                    if m.id() == *id {
                        return vec![Some(m)];
                    }
                }
            }
            enums::Update::EditChannelMessage(u) => {
                if let Wanted::Edited(id) = wanted {
                    let m = make(&u.message);
                    let same_chat = matches!(
                        (input_chat, m.peer()),
                        (enums::InputPeer::Channel(c), Some(enums::Peer::Channel(p)))
                            if c.channel_id == p.channel_id
                    );
                    if same_chat && m.id() == *id {
                        return vec![Some(m)];
                    }
                }
            }
            _ => {}
        }
    }
    match wanted {
        Wanted::Random(ids) => ids
            .iter()
            .map(|r| random_to_id.get(r).and_then(|id| by_id.get(id)).cloned())
            .collect(),
        Wanted::Edited(_) => Vec::new(),
    }
}

/// Converts `messages.affected*` answers into an update for the runner.
fn affected_update(channel: Option<i64>, pts: i32, pts_count: i32) -> enums::Updates {
    let update = match channel {
        Some(channel_id) => {
            enums::Update::DeleteChannelMessages(Box::new(types::UpdateDeleteChannelMessages {
                channel_id,
                messages: Vec::new(),
                pts,
                pts_count,
            }))
        }
        None => enums::Update::DeleteMessages(Box::new(types::UpdateDeleteMessages {
            messages: Vec::new(),
            pts,
            pts_count,
        })),
    };
    enums::Updates::UpdateShort(Box::new(types::UpdateShort { update, date: 0 }))
}

impl<N: Network> Client<N, SessionStore> {
    fn self_id(&self) -> Option<i64> {
        self.store().session().self_user().map(|u| u.id)
    }

    /// Sends a text message with already parsed entities.
    ///
    /// # Errors
    /// [`ResolveError::NotFound`] ("The message cannot be empty unless a file is provided") for
    /// empty text, resolution and request failures.
    pub async fn send_message(
        &self,
        peer: PeerRef<'_>,
        text: &str,
        opts: SendOptions,
    ) -> Result<Message, ResolveError> {
        let entity = self.get_input_entity(peer).await?;
        if text.is_empty() {
            return Err(ResolveError::NotFound(
                "The message cannot be empty unless a file is provided".into(),
            ));
        }
        let rnd = random_id();
        let req = functions::messages::SendMessage {
            no_webpage: !opts.link_preview,
            silent: opts.silent,
            background: false,
            clear_draft: false,
            noforwards: opts.noforwards,
            update_stickersets_order: false,
            invert_media: false,
            allow_paid_floodskip: false,
            peer: entity.clone(),
            reply_to: reply_to(opts.reply_to),
            message: text.to_owned(),
            random_id: rnd,
            reply_markup: None,
            entities: (!opts.entities.is_empty()).then_some(opts.entities),
            schedule_date: opts.schedule,
            schedule_repeat_period: None,
            send_as: opts.send_as,
            quick_reply_shortcut: None,
            effect: None,
            allow_paid_stars: None,
            suggested_post: None,
            rich_message: None,
        };
        let result = self.invoke(&req).await?;
        self.feed_own_updates(&result);
        if let enums::Updates::UpdateShortSentMessage(s) = &result {
            let raw = sent_message(s, &req, input_peer_to_peer(&entity, self.self_id()));
            return Ok(Message::new(raw, &HashMap::new(), Some(entity)));
        }
        response_messages(&result, &entity, &Wanted::Random(&[rnd]))
            .into_iter()
            .next()
            .flatten()
            .ok_or_else(|| {
                ResolveError::NotFound("The sent message was not found in the answer".into())
            })
    }

    /// Edits the text of a message (with already parsed entities).
    ///
    /// # Errors
    /// Resolution and request failures (`MESSAGE_NOT_MODIFIED` included).
    pub async fn edit_message(
        &self,
        peer: PeerRef<'_>,
        id: i32,
        text: &str,
        entities: Vec<enums::MessageEntity>,
        link_preview: bool,
    ) -> Result<Option<Message>, ResolveError> {
        let entity = self.get_input_entity(peer).await?;
        let req = functions::messages::EditMessage {
            no_webpage: !link_preview,
            invert_media: false,
            peer: entity.clone(),
            id,
            message: Some(text.to_owned()),
            media: None,
            reply_markup: None,
            entities: Some(entities),
            schedule_date: None,
            schedule_repeat_period: None,
            quick_reply_shortcut_id: None,
            rich_message: None,
        };
        let result = self.invoke(&req).await?;
        self.feed_own_updates(&result);
        Ok(response_messages(&result, &entity, &Wanted::Edited(id))
            .into_iter()
            .next()
            .flatten())
    }

    /// Deletes messages in chunks of 100; `revoke` deletes them for everyone.
    ///
    /// # Errors
    /// Resolution and request failures.
    pub async fn delete_messages(
        &self,
        peer: Option<PeerRef<'_>>,
        ids: &[i32],
        revoke: bool,
    ) -> Result<Vec<types::messages::AffectedMessages>, ResolveError> {
        let entity = match peer {
            Some(p) => Some(self.get_input_entity(p).await?),
            None => None,
        };
        let channel = entity.as_ref().and_then(input_channel_of);
        let channel_id = match &entity {
            Some(enums::InputPeer::Channel(c)) => Some(c.channel_id),
            _ => None,
        };
        let mut out = Vec::new();
        for chunk in ids.chunks(100) {
            let res = match &channel {
                Some(ch) => {
                    self.invoke(&functions::channels::DeleteMessages {
                        channel: ch.clone(),
                        id: chunk.to_vec(),
                    })
                    .await?
                }
                None => {
                    self.invoke(&functions::messages::DeleteMessages {
                        revoke,
                        id: chunk.to_vec(),
                    })
                    .await?
                }
            };
            let enums::messages::AffectedMessages::AffectedMessages(a) = res else {
                continue;
            };
            self.feed_own_updates(&affected_update(channel_id, a.pts, a.pts_count));
            out.push(*a);
        }
        Ok(out)
    }

    /// Forwards `ids` from `from` to `to`: the forwarded copies in order.
    ///
    /// # Errors
    /// Resolution and request failures.
    pub async fn forward_messages(
        &self,
        to: PeerRef<'_>,
        ids: &[i32],
        from: PeerRef<'_>,
        silent: bool,
    ) -> Result<Vec<Option<Message>>, ResolveError> {
        let to_peer = self.get_input_entity(to).await?;
        let from_peer = self.get_input_entity(from).await?;
        let random: Vec<i64> = ids.iter().map(|_| random_id()).collect();
        let req = functions::messages::ForwardMessages {
            silent,
            background: false,
            with_my_score: false,
            drop_author: false,
            drop_media_captions: false,
            noforwards: false,
            allow_paid_floodskip: false,
            from_ephemeral: false,
            from_peer,
            id: ids.to_vec(),
            random_id: random.clone(),
            to_peer: to_peer.clone(),
            top_msg_id: None,
            reply_to: None,
            schedule_date: None,
            schedule_repeat_period: None,
            send_as: None,
            quick_reply_shortcut: None,
            effect: None,
            video_timestamp: None,
            allow_paid_stars: None,
            suggested_post: None,
        };
        let result = self.invoke(&req).await?;
        self.feed_own_updates(&result);
        Ok(response_messages(
            &result,
            &to_peer,
            &Wanted::Random(&random),
        ))
    }

    /// Pins or unpins a message (`id <= 0` with unpin = unpin all).
    ///
    /// # Errors
    /// Resolution and request failures.
    pub async fn pin_message(
        &self,
        peer: PeerRef<'_>,
        id: i32,
        notify: bool,
        unpin: bool,
    ) -> Result<(), ResolveError> {
        let entity = self.get_input_entity(peer).await?;
        if unpin && id <= 0 {
            let res = self
                .invoke(&functions::messages::UnpinAllMessages {
                    peer: entity.clone(),
                    top_msg_id: None,
                    saved_peer_id: None,
                })
                .await?;
            let enums::messages::AffectedHistory::AffectedHistory(a) = res else {
                return Ok(());
            };
            let channel = match &entity {
                enums::InputPeer::Channel(c) => Some(c.channel_id),
                _ => None,
            };
            self.feed_own_updates(&affected_update(channel, a.pts, a.pts_count));
            return Ok(());
        }
        let result = self
            .invoke(&functions::messages::UpdatePinnedMessage {
                silent: !notify,
                unpin,
                pm_oneside: false,
                peer: entity,
                id,
            })
            .await?;
        self.feed_own_updates(&result);
        Ok(())
    }

    /// Marks messages up to `max_id` as read (`max_id = 0` reads everything).
    ///
    /// # Errors
    /// Resolution and request failures.
    pub async fn send_read_acknowledge(
        &self,
        peer: PeerRef<'_>,
        max_id: i32,
    ) -> Result<bool, ResolveError> {
        let entity = self.get_input_entity(peer).await?;
        if let Some(channel) = input_channel_of(&entity) {
            return Ok(self
                .invoke(&functions::channels::ReadHistory { channel, max_id })
                .await?);
        }
        let res = self
            .invoke(&functions::messages::ReadHistory {
                peer: entity,
                max_id,
            })
            .await?;
        let enums::messages::AffectedMessages::AffectedMessages(a) = res else {
            return Ok(true);
        };
        self.feed_own_updates(&affected_update(None, a.pts, a.pts_count));
        Ok(true)
    }
}

/// The message rebuilt from `updateShortSentMessage` and the request that produced it.
fn sent_message(
    s: &types::UpdateShortSentMessage,
    req: &functions::messages::SendMessage,
    peer: Option<enums::Peer>,
) -> enums::Message {
    let reply = req.reply_to.as_ref().and_then(|r| match r {
        enums::InputReplyTo::Message(m) => Some(m.reply_to_msg_id),
        _ => None,
    });
    enums::Message::Message(Box::new(types::Message {
        out: s.out,
        mentioned: false,
        media_unread: false,
        silent: false,
        post: false,
        from_scheduled: false,
        legacy: false,
        edit_hide: false,
        pinned: false,
        noforwards: false,
        invert_media: false,
        offline: false,
        video_processing_pending: false,
        paid_suggested_post_stars: false,
        paid_suggested_post_ton: false,
        id: s.id,
        from_id: None,
        from_boosts_applied: None,
        from_rank: None,
        peer_id: peer
            .unwrap_or_else(|| enums::Peer::User(Box::new(types::PeerUser { user_id: 0 }))),
        saved_peer_id: None,
        fwd_from: None,
        via_bot_id: None,
        via_business_bot_id: None,
        guestchat_via_from: None,
        reply_to: reply.map(|id| {
            enums::MessageReplyHeader::MessageReplyHeader(Box::new(types::MessageReplyHeader {
                reply_to_scheduled: false,
                forum_topic: false,
                quote: false,
                reply_to_ephemeral: false,
                reply_to_msg_id: Some(id),
                reply_to_peer_id: None,
                reply_from: None,
                reply_media: None,
                reply_to_top_id: None,
                quote_text: None,
                quote_entities: None,
                quote_offset: None,
                todo_item_id: None,
                poll_option: None,
                quote_rich: None,
            }))
        }),
        date: s.date,
        message: req.message.clone(),
        media: s.media.clone(),
        reply_markup: req.reply_markup.clone(),
        entities: s.entities.clone(),
        views: None,
        forwards: None,
        replies: None,
        edit_date: None,
        post_author: None,
        grouped_id: None,
        reactions: None,
        restriction_reason: None,
        ttl_period: s.ttl_period,
        quick_reply_shortcut_id: None,
        effect: None,
        factcheck: None,
        report_delivery_until_date: None,
        paid_message_stars: None,
        suggested_post: None,
        schedule_repeat_period: None,
        summary_from_language: None,
        rich_message: None,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use std::sync::{Arc, Mutex};

    use tl_api::runtime::{Identifiable, Serializable};

    use super::*;
    use crate::testkit::{Reply, message, raw_client as client};

    const USER: i64 = 4242;

    fn peer() -> enums::Peer {
        enums::Peer::User(Box::new(types::PeerUser { user_id: USER }))
    }

    fn random_of(body: &[u8]) -> i64 {
        // messages.sendMessage: ctor, flags, inputPeerUser (20 bytes), message string, random_id.
        let len = body[28] as usize;
        let mut at = 28 + 1 + len;
        at += (4 - at % 4) % 4;
        i64::from_le_bytes(body[at..at + 8].try_into().unwrap())
    }

    #[tokio::test]
    async fn short_sent_message_becomes_a_message() {
        let (c, _) = client(|body: &[u8]| {
            assert_eq!(
                body[..4],
                functions::messages::SendMessage::CONSTRUCTOR_ID.to_le_bytes()
            );
            let u =
                enums::Updates::UpdateShortSentMessage(Box::new(types::UpdateShortSentMessage {
                    out: true,
                    id: 77,
                    pts: 5,
                    pts_count: 1,
                    date: 1000,
                    media: None,
                    entities: None,
                    ttl_period: None,
                }));
            Reply::Ok(u.to_bytes())
        })
        .await;
        c.store()
            .session()
            .put_peer(tg_session::PeerEntry::user(USER, 9));
        let opts = SendOptions {
            reply_to: Some(3),
            ..SendOptions::default()
        };
        let m = c
            .send_message(PeerRef::Id(USER), "hey", opts)
            .await
            .unwrap();
        assert_eq!(
            (m.id(), m.date(), m.text(), m.out()),
            (77, 1000, "hey", true)
        );
        assert_eq!(m.chat_id(), Some(USER));
        assert_eq!(m.reply_to_msg_id(), Some(3));
    }

    #[tokio::test]
    async fn full_updates_are_matched_by_random_id() {
        let (c, _) = client(|body: &[u8]| {
            let rnd = random_of(body);
            let u = enums::Updates::Updates(Box::new(types::Updates {
                updates: vec![
                    enums::Update::MessageID(Box::new(types::UpdateMessageID {
                        id: 12,
                        random_id: rnd,
                    })),
                    enums::Update::NewMessage(Box::new(types::UpdateNewMessage {
                        message: message(11, peer()),
                        pts: 1,
                        pts_count: 1,
                    })),
                    enums::Update::NewMessage(Box::new(types::UpdateNewMessage {
                        message: message(12, peer()),
                        pts: 2,
                        pts_count: 1,
                    })),
                ],
                users: Vec::new(),
                chats: Vec::new(),
                date: 5,
                seq: 0,
            }));
            Reply::Ok(u.to_bytes())
        })
        .await;
        c.store()
            .session()
            .put_peer(tg_session::PeerEntry::user(USER, 9));
        let m = c
            .send_message(PeerRef::Id(USER), "hey", SendOptions::default())
            .await
            .unwrap();
        assert_eq!(m.id(), 12);
        let empty = c
            .send_message(PeerRef::Id(USER), "", SendOptions::default())
            .await;
        assert_eq!(
            empty.unwrap_err().to_string(),
            "The message cannot be empty unless a file is provided"
        );
    }

    #[tokio::test]
    async fn deletes_in_chunks_and_feeds_the_runner() {
        let calls = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&calls);
        let (c, _) = client(move |body: &[u8]| {
            assert_eq!(
                body[..4],
                functions::messages::DeleteMessages::CONSTRUCTOR_ID.to_le_bytes()
            );
            *seen.lock().unwrap() += 1;
            let a = enums::messages::AffectedMessages::AffectedMessages(Box::new(
                types::messages::AffectedMessages {
                    pts: 9,
                    pts_count: 1,
                },
            ));
            Reply::Ok(a.to_bytes())
        })
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        c.set_own_updates(crate::updates::OwnUpdates::for_tests(tx));
        c.store()
            .session()
            .put_peer(tg_session::PeerEntry::user(USER, 9));
        let ids: Vec<i32> = (1..=150).collect();
        let res = c
            .delete_messages(Some(PeerRef::Id(USER)), &ids, true)
            .await
            .unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(*calls.lock().unwrap(), 2);
        assert!(matches!(
            rx.recv().await,
            Some(enums::Updates::UpdateShort(_))
        ));
    }

    #[tokio::test]
    async fn protected_send_as_sets_its_flags() {
        let (c, log) = client(|_body: &[u8]| {
            let u =
                enums::Updates::UpdateShortSentMessage(Box::new(types::UpdateShortSentMessage {
                    out: true,
                    id: 5,
                    pts: 1,
                    pts_count: 1,
                    date: 1000,
                    media: None,
                    entities: None,
                    ttl_period: None,
                }));
            Reply::Ok(u.to_bytes())
        })
        .await;
        c.store()
            .session()
            .put_peer(tg_session::PeerEntry::user(USER, 9));
        let opts = SendOptions {
            noforwards: true,
            link_preview: false,
            send_as: Some(enums::InputPeer::InputPeerSelf),
            ..SendOptions::default()
        };
        c.send_message(PeerRef::Id(USER), "hey", opts)
            .await
            .unwrap();
        let sent = log
            .lock()
            .unwrap()
            .iter()
            .find(|b| b[..4] == functions::messages::SendMessage::CONSTRUCTOR_ID.to_le_bytes())
            .cloned()
            .unwrap();
        let flags = u32::from_le_bytes(sent[4..8].try_into().unwrap());
        // no_webpage (bit 1), send_as (bit 13), noforwards (bit 14).
        assert_eq!(
            flags & (1 << 1 | 1 << 13 | 1 << 14),
            1 << 1 | 1 << 13 | 1 << 14
        );
        assert!(sent.ends_with(&enums::InputPeer::InputPeerSelf.to_bytes()));
    }
}
