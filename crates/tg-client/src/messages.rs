//! Reading messages: the [`Message`] view, history and search paging
//! ([`Client::iter_messages`]) and fetching by id, with local range checks and stop rules.

use std::collections::HashMap;

use tg_session::PeerKind;
use tl_api::{enums, functions, types};

use crate::client::{Client, Network};
use crate::entity::{Entity, PeerRef, ResolveError, input_channel_of};
use crate::error::Error;
use crate::store::SessionStore;

/// Largest page requested at once.
pub const MAX_CHUNK_SIZE: i32 = 100;

fn peer_key(p: &enums::Peer) -> Option<(PeerKind, i64)> {
    match p {
        enums::Peer::User(u) => Some((PeerKind::User, u.user_id)),
        enums::Peer::Chat(c) => Some((PeerKind::Chat, c.chat_id)),
        enums::Peer::Channel(c) => Some((PeerKind::Channel, c.channel_id)),
        _ => None,
    }
}

/// Marked id of a `Peer`.
#[must_use]
pub fn marked_peer_id(p: &enums::Peer) -> Option<i64> {
    peer_key(p).map(|(k, id)| tg_session::peer::marked_id(k, id))
}

/// A message plus the sender and chat objects that came with it.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// The raw message (`message`, `messageService` or `messageEmpty`).
    pub raw: enums::Message,
    /// Sender, when it was part of the answer.
    pub sender: Option<Entity>,
    /// Chat, when it was part of the answer.
    pub chat: Option<Entity>,
    /// The input peer of the chat the message was fetched from.
    pub input_chat: Option<enums::InputPeer>,
}

impl Message {
    /// Builds the view, looking the sender and chat up in `entities` (keyed by marked id).
    #[must_use]
    pub fn new(
        raw: enums::Message,
        entities: &HashMap<i64, Entity>,
        input_chat: Option<enums::InputPeer>,
    ) -> Self {
        let mut m = Self {
            raw,
            sender: None,
            chat: None,
            input_chat,
        };
        m.sender = m.sender_id().and_then(|id| entities.get(&id).cloned());
        m.chat = m.chat_id().and_then(|id| entities.get(&id).cloned());
        if m.input_chat.is_none() {
            m.input_chat = m.chat.as_ref().and_then(Entity::input_peer);
        }
        m
    }

    /// Message id.
    #[must_use]
    pub fn id(&self) -> i32 {
        match &self.raw {
            enums::Message::Message(m) => m.id,
            enums::Message::Service(m) => m.id,
            enums::Message::Empty(m) => m.id,
            _ => 0,
        }
    }

    /// Unix date (0 for empty messages).
    #[must_use]
    pub fn date(&self) -> i32 {
        match &self.raw {
            enums::Message::Message(m) => m.date,
            enums::Message::Service(m) => m.date,
            _ => 0,
        }
    }

    /// Raw text (`message.message`); empty for service messages.
    #[must_use]
    pub fn text(&self) -> &str {
        match &self.raw {
            enums::Message::Message(m) => &m.message,
            _ => "",
        }
    }

    /// Whether we sent it.
    #[must_use]
    pub fn out(&self) -> bool {
        match &self.raw {
            enums::Message::Message(m) => m.out,
            enums::Message::Service(m) => m.out,
            _ => false,
        }
    }

    /// The chat the message belongs to.
    #[must_use]
    pub fn peer(&self) -> Option<&enums::Peer> {
        match &self.raw {
            enums::Message::Message(m) => Some(&m.peer_id),
            enums::Message::Service(m) => Some(&m.peer_id),
            enums::Message::Empty(m) => m.peer_id.as_ref(),
            _ => None,
        }
    }

    /// Marked id of the chat.
    #[must_use]
    pub fn chat_id(&self) -> Option<i64> {
        self.peer().and_then(marked_peer_id)
    }

    /// Marked id of the sender: `from_id` if present, otherwise the
    /// channel for posts, or the other user for incoming private messages.
    #[must_use]
    pub fn sender_id(&self) -> Option<i64> {
        let (from, peer, post, out) = match &self.raw {
            enums::Message::Message(m) => (m.from_id.as_ref(), &m.peer_id, m.post, m.out),
            enums::Message::Service(m) => (m.from_id.as_ref(), &m.peer_id, m.post, m.out),
            _ => return None,
        };
        if let Some(from) = from {
            return marked_peer_id(from);
        }
        if post || (!out && matches!(peer, enums::Peer::User(_))) {
            return marked_peer_id(peer);
        }
        None
    }

    /// `reply_to.reply_to_msg_id`.
    #[must_use]
    pub fn reply_to_msg_id(&self) -> Option<i32> {
        let reply = match &self.raw {
            enums::Message::Message(m) => m.reply_to.as_ref(),
            enums::Message::Service(m) => m.reply_to.as_ref(),
            _ => None,
        }?;
        match reply {
            enums::MessageReplyHeader::MessageReplyHeader(h) => h.reply_to_msg_id,
            _ => None,
        }
    }

    /// The full message, if it is a regular one.
    #[must_use]
    pub fn as_message(&self) -> Option<&types::Message> {
        match &self.raw {
            enums::Message::Message(m) => Some(m),
            _ => None,
        }
    }

    /// The service message, if it is one.
    #[must_use]
    pub fn as_service(&self) -> Option<&types::MessageService> {
        match &self.raw {
            enums::Message::Service(m) => Some(m),
            _ => None,
        }
    }

    /// Whether this is `messageEmpty`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self.raw, enums::Message::Empty(_))
    }
}

/// Marked id → entity map of an answer's users and chats.
#[must_use]
pub fn entity_map(users: &[enums::User], chats: &[enums::Chat]) -> HashMap<i64, Entity> {
    let mut map = HashMap::with_capacity(users.len().saturating_add(chats.len()));
    for u in users {
        if let enums::User::User(u) = u {
            let e = Entity::User(u.clone());
            if let Some(id) = e.marked_id() {
                map.insert(id, e);
            }
        }
    }
    for c in chats {
        let e = Entity::Chat(c.clone());
        if let Some(id) = e.marked_id() {
            map.insert(id, e);
        }
    }
    map
}

struct Page {
    messages: Vec<enums::Message>,
    users: Vec<enums::User>,
    chats: Vec<enums::Chat>,
    count: Option<i32>,
    next_rate: Option<i32>,
    complete: bool,
}

fn page_of(r: enums::messages::Messages) -> Page {
    match r {
        enums::messages::Messages::Messages(m) => {
            let m = *m;
            Page {
                count: None,
                messages: m.messages,
                users: m.users,
                chats: m.chats,
                next_rate: None,
                complete: true,
            }
        }
        enums::messages::Messages::Slice(m) => {
            let m = *m;
            Page {
                count: Some(m.count),
                next_rate: m.next_rate,
                messages: m.messages,
                users: m.users,
                chats: m.chats,
                complete: false,
            }
        }
        enums::messages::Messages::ChannelMessages(m) => {
            let m = *m;
            Page {
                count: Some(m.count),
                next_rate: None,
                messages: m.messages,
                users: m.users,
                chats: m.chats,
                complete: false,
            }
        }
        enums::messages::Messages::NotModified(m) => Page {
            count: Some(m.count),
            next_rate: None,
            messages: Vec::new(),
            users: Vec::new(),
            chats: Vec::new(),
            complete: true,
        },
        _ => Page {
            count: None,
            next_rate: None,
            messages: Vec::new(),
            users: Vec::new(),
            chats: Vec::new(),
            complete: true,
        },
    }
}

/// Arguments of [`Client::iter_messages`].
#[derive(Debug, Clone, Default)]
pub struct IterParams<'a> {
    /// `None` means no limit.
    pub limit: Option<i64>,
    /// `offset_date` (unix seconds).
    pub offset_date: Option<i32>,
    /// `offset_id`.
    pub offset_id: i32,
    /// `max_id` (exclusive).
    pub max_id: i32,
    /// `min_id` (exclusive).
    pub min_id: i32,
    /// `add_offset`.
    pub add_offset: i32,
    /// `search` query.
    pub search: Option<&'a str>,
    /// `filter`.
    pub filter: Option<enums::MessagesFilter>,
    /// `from_user`.
    pub from_user: Option<PeerRef<'a>>,
    /// `reply_to` (a topic or thread root).
    pub reply_to: Option<i32>,
    /// Oldest first.
    pub reverse: bool,
    /// `min_date` of a `messages.search` (unix seconds; search requests only).
    pub min_date: Option<i32>,
    /// `top_msg_id` of a `messages.search`: the forum topic to search in (search requests
    /// only; `reply_to` reads a thread without searching).
    pub top_msg_id: Option<i32>,
}

enum Req {
    History(functions::messages::GetHistory),
    Replies(functions::messages::GetReplies),
    Search(functions::messages::Search),
    Global(functions::messages::SearchGlobal),
}

impl Req {
    fn set_limit(&mut self, limit: i32) {
        match self {
            Self::History(r) => r.limit = limit,
            Self::Replies(r) => r.limit = limit,
            Self::Search(r) => r.limit = limit,
            Self::Global(r) => r.limit = limit,
        }
    }

    fn limit(&self) -> i32 {
        match self {
            Self::History(r) => r.limit,
            Self::Replies(r) => r.limit,
            Self::Search(r) => r.limit,
            Self::Global(r) => r.limit,
        }
    }

    fn add_offset_mut(&mut self) -> Option<&mut i32> {
        match self {
            Self::History(r) => Some(&mut r.add_offset),
            Self::Replies(r) => Some(&mut r.add_offset),
            Self::Search(r) => Some(&mut r.add_offset),
            Self::Global(_) => None,
        }
    }

    fn set_offset_id(&mut self, id: i32) {
        match self {
            Self::History(r) => r.offset_id = id,
            Self::Replies(r) => r.offset_id = id,
            Self::Search(r) => r.offset_id = id,
            Self::Global(r) => r.offset_id = id,
        }
    }
}

/// Paging state of `iter_messages`. Call [`MessagesIter::next`] until it returns `None`.
pub struct MessagesIter<'c, N> {
    client: &'c Client<N, SessionStore>,
    entity: Option<enums::InputPeer>,
    req: Option<Req>,
    from_id: Option<i64>,
    reverse: bool,
    left: i64,
    add_offset: i32,
    max_id: i64,
    min_id: i64,
    last_id: i64,
    buffer: std::collections::VecDeque<Message>,
    done: bool,
    /// Oldest date to return (unix seconds, 0 for none), checked here instead of by Telegram.
    min_date: i32,
    /// `count` of the last answer (total number of matching messages).
    pub total: Option<i32>,
}

impl<N> std::fmt::Debug for MessagesIter<'_, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessagesIter")
            .field("left", &self.left)
            .finish_non_exhaustive()
    }
}

impl<N: Network> Client<N, SessionStore> {
    /// Pages through the history or search results of `entity`; `entity = None` searches
    /// globally.
    ///
    /// # Errors
    /// Resolution failures; [`ResolveError::NotFound`] with "Cannot reverse global search".
    pub async fn iter_messages<'c>(
        &'c self,
        entity: Option<PeerRef<'_>>,
        p: IterParams<'_>,
    ) -> Result<MessagesIter<'c, N>, ResolveError> {
        let limit = p.limit.map_or(i64::MAX, |l| l.max(0));
        let entity = match entity {
            Some(e) => Some(self.get_input_entity(e).await?),
            None if p.reverse => {
                return Err(ResolveError::NotFound(
                    "Cannot reverse global search".into(),
                ));
            }
            None => None,
        };
        let mut it = MessagesIter {
            client: self,
            entity: entity.clone(),
            req: None,
            from_id: None,
            reverse: p.reverse,
            left: limit,
            add_offset: p.add_offset,
            max_id: i64::from(p.max_id),
            min_id: i64::from(p.min_id),
            last_id: if p.reverse { 0 } else { i64::MAX },
            buffer: std::collections::VecDeque::new(),
            done: false,
            min_date: 0,
            total: None,
        };
        let mut offset_id = p.offset_id;
        if p.reverse {
            offset_id = offset_id.max(p.min_id);
            if offset_id != 0 && p.max_id != 0 && p.max_id.saturating_sub(offset_id) <= 1 {
                it.done = true;
                return Ok(it);
            }
            if p.max_id == 0 {
                it.max_id = i64::MAX;
            }
        } else {
            offset_id = offset_id.max(p.max_id);
            if offset_id != 0 && p.min_id != 0 && offset_id.saturating_sub(p.min_id) <= 1 {
                it.done = true;
                return Ok(it);
            }
        }
        if p.reverse {
            if offset_id != 0 {
                offset_id = offset_id.saturating_add(1);
            } else if p.offset_date.is_none() {
                offset_id = 1;
            }
        }
        let mut from_user = None;
        if let Some(u) = p.from_user {
            let input = self.get_input_entity(u).await?;
            it.from_id = self.peer_id_of(&input).await?;
            from_user = Some(input);
        }
        let entity = match (entity, &from_user) {
            (None, Some(_)) => Some(enums::InputPeer::Empty),
            (e, _) => e,
        };
        it.entity.clone_from(&entity);
        let filter = p
            .filter
            .unwrap_or(enums::MessagesFilter::InputMessagesFilterEmpty);
        let filter_empty = matches!(filter, enums::MessagesFilter::InputMessagesFilterEmpty);
        let offset_date = p.offset_date.unwrap_or(0);
        let req = match &entity {
            None => Req::Global(functions::messages::SearchGlobal {
                broadcasts_only: false,
                groups_only: false,
                users_only: false,
                folder_id: None,
                community: None,
                q: p.search.unwrap_or("").to_owned(),
                filter,
                min_date: 0,
                max_date: offset_date,
                offset_rate: 0,
                offset_peer: enums::InputPeer::Empty,
                offset_id,
                limit: 1,
            }),
            Some(peer) if p.reply_to.is_some() => Req::Replies(functions::messages::GetReplies {
                peer: peer.clone(),
                msg_id: p.reply_to.unwrap_or(0),
                offset_id,
                offset_date,
                add_offset: p.add_offset,
                limit: 1,
                max_id: 0,
                min_id: 0,
                hash: 0,
            }),
            Some(peer) if p.search.is_some() || !filter_empty || from_user.is_some() => {
                let is_user = matches!(
                    peer,
                    enums::InputPeer::User(_) | enums::InputPeer::InputPeerSelf
                );
                if is_user {
                    from_user = None;
                } else {
                    it.from_id = None;
                }
                let q = p.search.unwrap_or("").to_owned();
                let mut min_date = p.min_date.unwrap_or(0);
                if q.is_empty() && min_date > 0 {
                    // Telegram answers an empty query that has a `min_date` with no messages, so
                    // the oldest date is checked while paging instead.
                    it.min_date = min_date;
                    min_date = 0;
                }
                let mut search = functions::messages::Search {
                    peer: peer.clone(),
                    q,
                    from_id: from_user,
                    saved_peer_id: None,
                    saved_reaction: None,
                    top_msg_id: p.top_msg_id,
                    filter,
                    min_date,
                    max_date: offset_date,
                    offset_id,
                    add_offset: p.add_offset,
                    limit: 0,
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                };
                if !filter_empty && p.offset_date.is_some() && p.search.is_none() && offset_id == 0
                {
                    // A filtered search does not start reliably from `max_date` alone: find the
                    // newest message before the date in the history and start from its id.
                    let mut probe = MessagesIter {
                        client: self,
                        entity: Some(peer.clone()),
                        req: Some(Req::History(functions::messages::GetHistory {
                            peer: peer.clone(),
                            offset_id: 0,
                            offset_date,
                            add_offset: 0,
                            limit: 1,
                            max_id: 0,
                            min_id: 0,
                            hash: 0,
                        })),
                        from_id: None,
                        reverse: false,
                        left: 1,
                        add_offset: 0,
                        max_id: 0,
                        min_id: 0,
                        last_id: i64::MAX,
                        buffer: std::collections::VecDeque::new(),
                        done: false,
                        min_date: 0,
                        total: None,
                    };
                    if let Some(m) = probe.next().await? {
                        search.offset_id = m.id().saturating_add(1);
                    }
                }
                Req::Search(search)
            }
            Some(peer) => Req::History(functions::messages::GetHistory {
                peer: peer.clone(),
                offset_id,
                offset_date,
                add_offset: p.add_offset,
                limit: 1,
                max_id: 0,
                min_id: 0,
                hash: 0,
            }),
        };
        it.req = Some(req);
        if limit == 0 {
            let page = it.fetch().await?;
            it.total = Some(
                page.count
                    .unwrap_or_else(|| i32::try_from(page.messages.len()).unwrap_or(i32::MAX)),
            );
            it.done = true;
            return Ok(it);
        }
        if p.reverse
            && let Some(add) = it.req.as_mut().and_then(Req::add_offset_mut)
        {
            *add = add.saturating_sub(MAX_CHUNK_SIZE);
        }
        Ok(it)
    }

    /// `get_peer_id` for an input peer (`InputPeerSelf` asks for the logged-in user).
    async fn peer_id_of(&self, input: &enums::InputPeer) -> Result<Option<i64>, ResolveError> {
        Ok(match input {
            enums::InputPeer::User(u) => Some(u.user_id),
            enums::InputPeer::Chat(c) => {
                Some(tg_session::peer::marked_id(PeerKind::Chat, c.chat_id))
            }
            enums::InputPeer::Channel(c) => {
                Some(tg_session::peer::marked_id(PeerKind::Channel, c.channel_id))
            }
            enums::InputPeer::InputPeerSelf => match self.store().session().self_user() {
                Some(me) => Some(me.id),
                None => self.get_me().await?.map(|u| u.id),
            },
            _ => None,
        })
    }

    /// Messages by id, in request order: `None` for
    /// missing ids or ids that belong to another chat.
    ///
    /// # Errors
    /// Resolution or request failures.
    pub async fn get_messages_by_id(
        &self,
        entity: Option<PeerRef<'_>>,
        ids: &[i32],
    ) -> Result<Vec<Option<Message>>, ResolveError> {
        let entity = match entity {
            Some(e) => Some(self.get_input_entity(e).await?),
            None => None,
        };
        let channel = entity.as_ref().and_then(input_channel_of);
        let expected = match (&entity, &channel) {
            (Some(e), None) => self.peer_id_of(e).await?,
            _ => None,
        };
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(usize::try_from(MAX_CHUNK_SIZE).unwrap_or(100)) {
            let input: Vec<enums::InputMessage> = chunk
                .iter()
                .map(|&id| enums::InputMessage::ID(Box::new(types::InputMessageID { id })))
                .collect();
            let answer = match &channel {
                Some(ch) => {
                    let res = self
                        .invoke(&functions::channels::GetMessages {
                            channel: ch.clone(),
                            id: input,
                        })
                        .await;
                    match res {
                        Ok(r) => r,
                        Err(Error::Rpc(e)) if e.message == "MESSAGE_IDS_EMPTY" => {
                            out.extend(chunk.iter().map(|_| None));
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                None => {
                    self.invoke(&functions::messages::GetMessages { id: input })
                        .await?
                }
            };
            let page = page_of(answer);
            if page.messages.is_empty() && page.complete && page.count.is_some() {
                out.extend(chunk.iter().map(|_| None));
                continue;
            }
            let entities = entity_map(&page.users, &page.chats);
            for raw in page.messages {
                let msg = Message::new(raw, &entities, entity.clone());
                let foreign = expected.is_some_and(|want| msg.chat_id() != Some(want));
                out.push((!msg.is_empty() && !foreign).then_some(msg));
            }
        }
        Ok(out)
    }
}

impl<N: Network> MessagesIter<'_, N> {
    async fn fetch(&mut self) -> Result<Page, ResolveError> {
        let Some(req) = &self.req else {
            return Ok(page_of(enums::messages::Messages::NotModified(Box::new(
                types::messages::MessagesNotModified { count: 0 },
            ))));
        };
        let client = self.client;
        let r = match req {
            Req::History(r) => client.invoke(r).await?,
            Req::Replies(r) => client.invoke(r).await?,
            Req::Search(r) => client.invoke(r).await?,
            Req::Global(r) => client.invoke(r).await?,
        };
        Ok(page_of(r))
    }

    fn in_range(&self, id: i64) -> bool {
        if self.entity.is_some() {
            if self.reverse {
                if id <= self.last_id || id >= self.max_id {
                    return false;
                }
            } else if id >= self.last_id || id <= self.min_id {
                return false;
            }
        }
        true
    }

    /// Loads one page into the buffer. Returns true when it was the last one.
    async fn load_next_chunk(&mut self) -> Result<bool, ResolveError> {
        let chunk =
            i32::try_from(self.left.min(i64::from(MAX_CHUNK_SIZE))).unwrap_or(MAX_CHUNK_SIZE);
        let reverse = self.reverse;
        let add_offset = self.add_offset;
        if let Some(req) = self.req.as_mut() {
            req.set_limit(chunk);
            if reverse
                && chunk != MAX_CHUNK_SIZE
                && let Some(add) = req.add_offset_mut()
            {
                *add = add_offset.saturating_sub(chunk);
            }
        }
        let page = self.fetch().await?;
        self.total = Some(
            page.count
                .unwrap_or_else(|| i32::try_from(page.messages.len()).unwrap_or(i32::MAX)),
        );
        let entities = entity_map(&page.users, &page.chats);
        let first_id = page.messages.first().map(message_id);
        let empty = page.messages.is_empty();
        let mut raws = page.messages;
        if reverse {
            raws.reverse();
        }
        for raw in raws {
            if matches!(raw, enums::Message::Empty(_)) {
                continue;
            }
            let msg = Message::new(raw, &entities, self.entity.clone());
            if self.from_id.is_some() && msg.sender_id() != self.from_id {
                continue;
            }
            let id = i64::from(msg.id());
            if !self.in_range(id) {
                return Ok(true);
            }
            if msg.date() < self.min_date {
                // Newest first, so nothing after this one is new enough.
                if self.reverse {
                    continue;
                }
                return Ok(true);
            }
            self.last_id = id;
            self.buffer.push_back(msg);
        }
        let limit = self.req.as_ref().map_or(0, Req::limit);
        if page.complete || empty || (!reverse && first_id.is_some_and(|id| id <= limit)) {
            return Ok(true);
        }
        let Some(last) = self.buffer.back() else {
            return Ok(true);
        };
        let (last_id, last_date, last_chat) = (last.id(), last.date(), last.input_chat.clone());
        if let Some(req) = self.req.as_mut() {
            req.set_offset_id(if reverse {
                last_id.saturating_add(1)
            } else {
                last_id
            });
            match req {
                Req::Search(r) => r.max_date = 0,
                Req::History(r) => r.offset_date = last_date,
                Req::Replies(r) => r.offset_date = last_date,
                // searchGlobal has no `offset_date`; the rate, peer and id carry the position.
                Req::Global(r) => {
                    r.offset_peer = last_chat.unwrap_or(enums::InputPeer::Empty);
                    r.offset_rate = page.next_rate.unwrap_or(0);
                }
            }
        }
        Ok(false)
    }

    /// The next message, fetching pages as needed.
    ///
    /// # Errors
    /// Request failures.
    pub async fn next(&mut self) -> Result<Option<Message>, ResolveError> {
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
        let Some(m) = self.buffer.pop_front() else {
            return Ok(None);
        };
        self.left = self.left.saturating_sub(1);
        Ok(Some(m))
    }

    /// Collects everything that is left.
    ///
    /// # Errors
    /// Request failures.
    pub async fn collect(mut self) -> Result<Vec<Message>, ResolveError> {
        let mut out = Vec::new();
        while let Some(m) = self.next().await? {
            out.push(m);
        }
        Ok(out)
    }
}

fn message_id(m: &enums::Message) -> i32 {
    match m {
        enums::Message::Message(m) => m.id,
        enums::Message::Service(m) => m.id,
        enums::Message::Empty(m) => m.id,
        _ => 0,
    }
}

#[cfg(test)]
#[path = "messages_tests.rs"]
mod tests;
