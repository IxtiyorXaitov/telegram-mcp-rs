//! Turning ids, usernames, phone numbers and links into peers (`get_input_entity`,
//! `get_entity`, `get_me`), with the error messages clients see when that fails.

use tg_session::peer::{ParsedUsername, parse_phone, parse_username, resolve_id};
use tg_session::{InputPeerRef, PeerKey, PeerKind};
use tl_api::{Entities as _, enums, functions, types};

use crate::client::{Client, Network};
use crate::error::Error;
use crate::store::SessionStore;

/// Anything that names a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRef<'a> {
    /// A marked id (Bot API style), or a bare positive id.
    Id(i64),
    /// An exact peer.
    Peer(PeerKind, i64),
    /// `me`, a username, `t.me` link, invite link, phone number or display name.
    Text(&'a str),
}

/// A full user or chat object.
#[derive(Debug, Clone, PartialEq)]
pub enum Entity {
    /// `user`.
    User(Box<types::User>),
    /// `chat`, `chatForbidden`, `channel` or `channelForbidden`.
    Chat(enums::Chat),
}

impl Entity {
    fn from_user(u: enums::User) -> Option<Self> {
        match u {
            enums::User::User(u) => Some(Self::User(u)),
            _ => None,
        }
    }

    /// Kind and bare id.
    #[must_use]
    pub fn peer(&self) -> Option<(PeerKind, i64)> {
        match self {
            Self::User(u) => Some((PeerKind::User, u.id)),
            Self::Chat(c) => chat_peer(c),
        }
    }

    /// Bot API style marked id.
    #[must_use]
    pub fn marked_id(&self) -> Option<i64> {
        self.peer()
            .map(|(k, id)| tg_session::peer::marked_id(k, id))
    }

    /// Input peer for this entity; the logged-in user becomes `inputPeerSelf`.
    #[must_use]
    pub fn input_peer(&self) -> Option<enums::InputPeer> {
        match self {
            Self::User(u) if u.is_self => Some(enums::InputPeer::InputPeerSelf),
            Self::User(u) => Some(user_peer(u.id, u.access_hash.unwrap_or(0))),
            Self::Chat(enums::Chat::Chat(c)) => Some(chat_input(c.id)),
            Self::Chat(enums::Chat::Forbidden(c)) => Some(chat_input(c.id)),
            Self::Chat(enums::Chat::Channel(c)) => {
                Some(channel_peer(c.id, c.access_hash.unwrap_or(0)))
            }
            Self::Chat(enums::Chat::ChannelForbidden(c)) => Some(channel_peer(c.id, c.access_hash)),
            Self::Chat(_) => None,
        }
    }
}

fn chat_peer(c: &enums::Chat) -> Option<(PeerKind, i64)> {
    match c {
        enums::Chat::Chat(c) => Some((PeerKind::Chat, c.id)),
        enums::Chat::Forbidden(c) => Some((PeerKind::Chat, c.id)),
        enums::Chat::Channel(c) => Some((PeerKind::Channel, c.id)),
        enums::Chat::ChannelForbidden(c) => Some((PeerKind::Channel, c.id)),
        _ => None,
    }
}

fn user_peer(user_id: i64, access_hash: i64) -> enums::InputPeer {
    enums::InputPeer::User(Box::new(types::InputPeerUser {
        user_id,
        access_hash,
    }))
}

fn chat_input(chat_id: i64) -> enums::InputPeer {
    enums::InputPeer::Chat(Box::new(types::InputPeerChat { chat_id }))
}

fn channel_peer(channel_id: i64, access_hash: i64) -> enums::InputPeer {
    enums::InputPeer::Channel(Box::new(types::InputPeerChannel {
        channel_id,
        access_hash,
    }))
}

/// Converts a cached reference to an input peer.
#[must_use]
pub fn input_peer_of(r: InputPeerRef) -> enums::InputPeer {
    match r {
        InputPeerRef::User {
            user_id,
            access_hash,
        } => user_peer(user_id, access_hash),
        InputPeerRef::Chat { chat_id } => chat_input(chat_id),
        InputPeerRef::Channel {
            channel_id,
            access_hash,
        } => channel_peer(channel_id, access_hash),
    }
}

/// `InputUser` for a user peer (`inputPeerSelf` or `inputPeerUser`), `None` otherwise.
#[must_use]
pub fn input_user_of(p: &enums::InputPeer) -> Option<enums::InputUser> {
    match p {
        enums::InputPeer::InputPeerSelf => Some(enums::InputUser::InputUserSelf),
        enums::InputPeer::User(u) => {
            Some(enums::InputUser::InputUser(Box::new(types::InputUser {
                user_id: u.user_id,
                access_hash: u.access_hash,
            })))
        }
        _ => None,
    }
}

/// `InputChannel` for a channel peer, `None` otherwise.
#[must_use]
pub fn input_channel_of(p: &enums::InputPeer) -> Option<enums::InputChannel> {
    match p {
        enums::InputPeer::Channel(c) => Some(enums::InputChannel::InputChannel(Box::new(
            types::InputChannel {
                channel_id: c.channel_id,
                access_hash: c.access_hash,
            },
        ))),
        _ => None,
    }
}

/// Why a peer could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// The peer was not found or the input is invalid; the message is shown to the caller.
    #[error("{0}")]
    NotFound(String),
    /// The request failed.
    #[error(transparent)]
    Rpc(#[from] Error),
    /// A chat access policy refused the resolved peer; the message, if any, is safe to show.
    #[error("{}", .0.as_deref().unwrap_or("access denied"))]
    Denied(Option<String>),
    /// A saved nickname or free-text reference did not resolve: the instruction to ask the user,
    /// returned to the caller as is.
    #[error("{0}")]
    AskUser(String),
}

const ENTITIES_DOC: &str = "The account has not seen this peer yet: open the chat, resolve its username or list dialogs first.";

/// `PeerX(field=id)` and the class name, as they appear in the not-found message.
fn peer_repr(kind: PeerKind, id: i64) -> (String, &'static str) {
    match kind {
        PeerKind::User => (format!("PeerUser(user_id={id})"), "PeerUser"),
        PeerKind::Chat => (format!("PeerChat(chat_id={id})"), "PeerChat"),
        PeerKind::Channel => (format!("PeerChannel(channel_id={id})"), "PeerChannel"),
    }
}

fn rpc_message(e: &Error) -> Option<&str> {
    match e {
        Error::Rpc(r) => Some(r.message.as_str()),
        _ => None,
    }
}

impl<N: Network> Client<N, SessionStore> {
    /// The logged-in user (`users.getUsers([inputUserSelf])`), or `None` when not authorized.
    ///
    /// # Errors
    /// Request failures other than 401.
    pub async fn get_me(&self) -> Result<Option<Box<types::User>>, Error> {
        let users = match self
            .invoke(&functions::users::GetUsers {
                id: vec![enums::InputUser::InputUserSelf],
            })
            .await
        {
            Ok(u) => u,
            Err(Error::Rpc(r)) if r.code == 401 => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(enums::User::User(me)) = users.into_iter().next() else {
            return Ok(None);
        };
        let session = self.store().session();
        if session.self_user().is_none() {
            let user = tg_session::SelfUser {
                id: me.id,
                bot: me.bot,
            };
            if let Err(e) = session.set_self_user(Some(user)).await {
                tracing::warn!(error = %e, "could not save the logged-in user");
            }
        }
        Ok(Some(me))
    }

    /// Input peer for `peer`: `me` / `self`, then the session cache, then the network. Text is
    /// resolved as a phone number, username or link; an uncached user or channel id is asked
    /// for with access hash 0; a basic chat id needs no lookup.
    ///
    /// # Errors
    /// [`ResolveError::NotFound`] with the not-found message, or a request failure.
    pub async fn get_input_entity(
        &self,
        peer: PeerRef<'_>,
    ) -> Result<enums::InputPeer, ResolveError> {
        let session = self.store().session();
        let (kind, id) = match peer {
            PeerRef::Text(s) => {
                if s == "me" || s == "self" {
                    return Ok(enums::InputPeer::InputPeerSelf);
                }
                if let Some(r) = session.resolve(PeerKey::Text(s)) {
                    return Ok(input_peer_of(r));
                }
                let entity = self.entity_from_string(s).await?;
                return entity.input_peer().ok_or_else(|| {
                    ResolveError::NotFound(format!(
                        "Cannot find any entity corresponding to \"{s}\""
                    ))
                });
            }
            PeerRef::Id(id) => {
                if let Some(r) = session.resolve(PeerKey::Id(id)) {
                    return Ok(input_peer_of(r));
                }
                let (bare, kind) = resolve_id(id);
                (kind, bare)
            }
            PeerRef::Peer(kind, id) => {
                if let Some(r) = session.resolve(PeerKey::Peer(kind, id)) {
                    return Ok(input_peer_of(r));
                }
                (kind, id)
            }
        };
        match kind {
            PeerKind::User => {
                let users = self
                    .invoke(&functions::users::GetUsers {
                        id: vec![enums::InputUser::InputUser(Box::new(types::InputUser {
                            user_id: id,
                            access_hash: 0,
                        }))],
                    })
                    .await?;
                if let Some(input) = users
                    .into_iter()
                    .next()
                    .and_then(Entity::from_user)
                    .and_then(|e| e.input_peer())
                {
                    return Ok(input);
                }
            }
            PeerKind::Chat => return Ok(chat_input(id)),
            PeerKind::Channel => {
                let res = self
                    .invoke(&functions::channels::GetChannels {
                        id: vec![enums::InputChannel::InputChannel(Box::new(
                            types::InputChannel {
                                channel_id: id,
                                access_hash: 0,
                            },
                        ))],
                    })
                    .await;
                match res {
                    Ok(chats) => {
                        if let Some(input) = chats
                            .chats()
                            .first()
                            .and_then(|c| Entity::Chat(c.clone()).input_peer())
                        {
                            return Ok(input);
                        }
                    }
                    Err(e) if rpc_message(&e) == Some("CHANNEL_INVALID") => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let (repr, class) = peer_repr(kind, id);
        Err(ResolveError::NotFound(format!(
            "Could not find the input entity for {repr} ({class}). {ENTITIES_DOC}"
        )))
    }

    /// Full object for one peer: always asks the server.
    ///
    /// # Errors
    /// [`ResolveError::NotFound`] with the not-found message, or a request failure.
    pub async fn get_entity(&self, peer: PeerRef<'_>) -> Result<Entity, ResolveError> {
        if let PeerRef::Text(s) = peer {
            return self.entity_from_string(s).await;
        }
        let input = self.get_input_entity(peer).await?;
        self.entity_of_input(&input).await
    }

    /// Fetches the full object for an input peer.
    ///
    /// # Errors
    /// Request failures; [`ResolveError::NotFound`] when the server returns nothing.
    pub async fn entity_of_input(&self, input: &enums::InputPeer) -> Result<Entity, ResolveError> {
        let missing = || ResolveError::NotFound("The server returned no entity".into());
        if let Some(user) = input_user_of(input) {
            let users = self
                .invoke(&functions::users::GetUsers { id: vec![user] })
                .await?;
            return users
                .into_iter()
                .next()
                .and_then(Entity::from_user)
                .ok_or_else(missing);
        }
        if let Some(channel) = input_channel_of(input) {
            let chats = self
                .invoke(&functions::channels::GetChannels { id: vec![channel] })
                .await?;
            return chats
                .chats()
                .first()
                .cloned()
                .map(Entity::Chat)
                .ok_or_else(missing);
        }
        if let enums::InputPeer::Chat(c) = input {
            let chats = self
                .invoke(&functions::messages::GetChats {
                    id: vec![c.chat_id],
                })
                .await?;
            return chats
                .chats()
                .first()
                .cloned()
                .map(Entity::Chat)
                .ok_or_else(missing);
        }
        Err(missing())
    }

    /// Resolves a phone number, username, `t.me` link or invite link over the network.
    async fn entity_from_string(&self, s: &str) -> Result<Entity, ResolveError> {
        let not_found =
            || ResolveError::NotFound(format!("Cannot find any entity corresponding to \"{s}\""));
        if let Some(phone) = parse_phone(s) {
            let contacts = match self
                .invoke(&functions::contacts::GetContacts { hash: 0 })
                .await
            {
                Ok(c) => c,
                Err(e) if rpc_message(&e) == Some("BOT_METHOD_INVALID") => {
                    return Err(ResolveError::NotFound(
                        "Cannot get entity by phone number as a bot (try using integer IDs, not strings)"
                            .into(),
                    ));
                }
                Err(e) => return Err(e.into()),
            };
            return contacts
                .users()
                .iter()
                .find(|u| matches!(u, enums::User::User(u) if u.phone.as_deref() == Some(phone.as_str())))
                .cloned()
                .and_then(Entity::from_user)
                .ok_or_else(not_found);
        }
        if s.eq_ignore_ascii_case("me") || s.eq_ignore_ascii_case("self") {
            return self.get_me().await?.map(Entity::User).ok_or_else(not_found);
        }
        match parse_username(s) {
            ParsedUsername::Invite(hash) => {
                let invite = self
                    .invoke(&functions::messages::CheckChatInvite { hash })
                    .await?;
                match invite {
                    enums::ChatInvite::ChatInvite(_) => {
                        return Err(ResolveError::NotFound(
                            "Cannot get entity from a channel (or group) that you are not part of. Join the group and retry"
                                .into(),
                        ));
                    }
                    enums::ChatInvite::Already(a) => return Ok(Entity::Chat(a.chat)),
                    _ => {}
                }
            }
            ParsedUsername::Username(username) => {
                let res = self
                    .invoke(&functions::contacts::ResolveUsername {
                        username: username.clone(),
                        referer: None,
                    })
                    .await;
                let resolved = match res {
                    Ok(enums::contacts::ResolvedPeer::ResolvedPeer(r)) => Some(r),
                    Ok(_) => None,
                    Err(e) if rpc_message(&e) == Some("USERNAME_NOT_OCCUPIED") => {
                        return Err(ResolveError::NotFound(format!(
                            "No user has \"{username}\" as username"
                        )));
                    }
                    Err(e) => return Err(e.into()),
                };
                if let Some(r) = resolved {
                    let found = match &r.peer {
                        enums::Peer::User(p) => r
                            .users
                            .iter()
                            .find(|u| matches!(u, enums::User::User(u) if u.id == p.user_id))
                            .cloned()
                            .and_then(Entity::from_user),
                        enums::Peer::Chat(p) => find_chat(&r.chats, PeerKind::Chat, p.chat_id),
                        enums::Peer::Channel(p) => {
                            find_chat(&r.chats, PeerKind::Channel, p.channel_id)
                        }
                        _ => None,
                    };
                    if let Some(e) = found {
                        return Ok(e);
                    }
                }
            }
            ParsedUsername::Invalid => {}
        }
        if let Some(r) = self.store().session().resolve(PeerKey::Text(s)) {
            match self.entity_of_input(&input_peer_of(r)).await {
                Ok(e) => return Ok(e),
                Err(ResolveError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Err(not_found())
    }
}

fn find_chat(chats: &[enums::Chat], kind: PeerKind, id: i64) -> Option<Entity> {
    chats
        .iter()
        .find(|c| chat_peer(c) == Some((kind, id)))
        .cloned()
        .map(Entity::Chat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_repr_formats_class_and_id() {
        assert_eq!(peer_repr(PeerKind::User, 5).0, "PeerUser(user_id=5)");
        assert_eq!(
            peer_repr(PeerKind::Channel, 7),
            ("PeerChannel(channel_id=7)".into(), "PeerChannel")
        );
    }

    #[test]
    fn input_conversions() {
        let p = input_peer_of(InputPeerRef::Channel {
            channel_id: 3,
            access_hash: 4,
        });
        let Some(enums::InputChannel::InputChannel(c)) = input_channel_of(&p) else {
            unreachable!()
        };
        assert_eq!((c.channel_id, c.access_hash), (3, 4));
        assert!(input_user_of(&p).is_none());
        assert_eq!(
            input_user_of(&enums::InputPeer::InputPeerSelf),
            Some(enums::InputUser::InputUserSelf)
        );
        let chat = Entity::Chat(enums::Chat::Forbidden(Box::new(types::ChatForbidden {
            id: 9,
            title: String::new(),
        })));
        assert_eq!(chat.marked_id(), Some(-9));
        assert_eq!(chat.input_peer(), Some(chat_input(9)));
    }
}
