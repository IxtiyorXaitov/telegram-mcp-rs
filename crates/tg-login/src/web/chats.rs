//! The chat list of the chat picker: loaded a page at a time, and searchable by name or
//! username, so chats far down the list can be chosen too.
//!
//! One task per account walks the dialog list and keeps what it has loaded; the page asks it
//! for further pages as the user scrolls. Search looks through the loaded chats and asks
//! Telegram for chats and people with a matching name, which also finds old chats that were
//! never loaded.

use std::sync::Arc;

use serde::Serialize;
use tg_client::{Entity, dialogs::display_name};
use tl_api::{enums, functions};
use tokio::sync::{mpsc, oneshot};

use crate::TgClient;

/// Chats per page.
pub(crate) const PAGE: usize = 100;
/// Most chats a search returns.
const SEARCH_LIMIT: usize = 100;

/// A chat as the picker shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ChatView {
    pub(crate) id: i64,
    pub(crate) title: String,
    pub(crate) kind: &'static str,
    pub(crate) username: Option<String>,
}

pub(crate) fn chat_view(entity: &Entity, id: i64, title: String) -> ChatView {
    let (kind, username) = match entity {
        Entity::User(u) => (
            if u.is_self {
                "saved"
            } else if u.bot {
                "bot"
            } else {
                "user"
            },
            u.username.clone(),
        ),
        Entity::Chat(enums::Chat::Channel(c)) => (
            if c.megagroup { "group" } else { "channel" },
            c.username.clone(),
        ),
        Entity::Chat(enums::Chat::ChannelForbidden(c)) => {
            (if c.megagroup { "group" } else { "channel" }, None)
        }
        Entity::Chat(_) => ("group", None),
    };
    ChatView {
        id,
        title,
        kind,
        username,
    }
}

/// A page of chats, and whether more follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Page {
    pub(crate) chats: Vec<ChatView>,
    pub(crate) more: bool,
}

enum Ask {
    Page {
        offset: usize,
        limit: usize,
        reply: oneshot::Sender<Result<Page, String>>,
    },
    Search {
        query: String,
        reply: oneshot::Sender<Result<Page, String>>,
    },
}

/// The chat list of one account.
pub(crate) struct Pager {
    pub(crate) label: String,
    client: Arc<TgClient>,
    tx: mpsc::Sender<Ask>,
}

impl Pager {
    /// Starts walking the chat list of `client`, for the account `label`.
    pub(crate) fn start(label: String, client: Arc<TgClient>) -> Self {
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(walk(Arc::clone(&client), rx));
        Self { label, client, tx }
    }

    /// Whether the task still runs, for `label` with `client`. The page replaces its client
    /// when it switches accounts, and a pager of a client that was let go cannot load more.
    pub(crate) fn serves(&self, label: &str, client: &Arc<TgClient>) -> bool {
        !self.tx.is_closed() && self.label == label && Arc::ptr_eq(&self.client, client)
    }

    /// The chats from `offset` on, at most `limit` of them.
    pub(crate) async fn page(&self, offset: usize, limit: usize) -> Result<Page, String> {
        let (reply, rx) = oneshot::channel();
        self.ask(
            Ask::Page {
                offset,
                limit,
                reply,
            },
            rx,
        )
        .await
    }

    /// The chats whose name, username or id matches `query`.
    pub(crate) async fn search(&self, query: String) -> Result<Page, String> {
        let (reply, rx) = oneshot::channel();
        self.ask(Ask::Search { query, reply }, rx).await
    }

    async fn ask(
        &self,
        ask: Ask,
        rx: oneshot::Receiver<Result<Page, String>>,
    ) -> Result<Page, String> {
        let gone = || "The chat list stopped. Try again.".to_owned();
        self.tx.send(ask).await.map_err(|_| gone())?;
        rx.await.map_err(|_| gone())?
    }
}

/// Answers the page's requests, loading dialogs as far as they need.
async fn walk(client: Arc<TgClient>, mut rx: mpsc::Receiver<Ask>) {
    let mut loaded: Vec<ChatView> = Vec::new();
    let mut iter = match client
        .iter_dialogs(tg_client::DialogParams::default())
        .await
    {
        Ok(it) => it,
        Err(e) => {
            let message = format!("The chat list could not be loaded: {e}");
            while let Some(ask) = rx.recv().await {
                let (Ask::Page { reply, .. } | Ask::Search { reply, .. }) = ask;
                let _ = reply.send(Err(message.clone()));
            }
            return;
        }
    };
    let mut done = false;
    while let Some(ask) = rx.recv().await {
        match ask {
            Ask::Page {
                offset,
                limit,
                reply,
            } => {
                let want = offset.saturating_add(limit);
                let mut failed = None;
                while !done && loaded.len() < want {
                    match iter.next().await {
                        Ok(Some(d)) if d.id() != 0 => {
                            loaded.push(chat_view(&d.entity, d.id(), d.name()));
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => done = true,
                        Err(e) => {
                            failed = Some(format!("The chat list could not be loaded: {e}"));
                            break;
                        }
                    }
                }
                let answer = match failed {
                    Some(e) if loaded.len() <= offset => Err(e),
                    _ => Ok(page_of(&loaded, offset, limit, done)),
                };
                let _ = reply.send(answer);
            }
            Ask::Search { query, reply } => {
                let found = search_telegram(&client, &query).await;
                let _ = reply.send(Ok(merge(&loaded, &query, found)));
            }
        }
    }
}

/// `limit` chats of `loaded` from `offset`.
fn page_of(loaded: &[ChatView], offset: usize, limit: usize, done: bool) -> Page {
    let end = offset.saturating_add(limit).min(loaded.len());
    Page {
        chats: loaded
            .get(offset.min(end)..end)
            .unwrap_or_default()
            .to_vec(),
        more: !done || end < loaded.len(),
    }
}

/// Whether `chat` matches the search text: part of its name or username, or its id.
pub(crate) fn matches(chat: &ChatView, query: &str) -> bool {
    let q = query.trim().trim_start_matches('@').to_lowercase();
    if q.is_empty() {
        return true;
    }
    chat.title.to_lowercase().contains(&q)
        || chat
            .username
            .as_deref()
            .is_some_and(|u| u.to_lowercase().contains(&q))
        || q.parse::<i64>().is_ok_and(|id| id == chat.id)
}

/// The loaded chats that match, then those Telegram found, without repeats.
fn merge(loaded: &[ChatView], query: &str, found: Vec<ChatView>) -> Page {
    let mut chats: Vec<ChatView> = loaded
        .iter()
        .filter(|c| matches(c, query))
        .cloned()
        .collect();
    for chat in found {
        if !chats.iter().any(|c| c.id == chat.id) {
            chats.push(chat);
        }
    }
    chats.truncate(SEARCH_LIMIT);
    Page { chats, more: false }
}

/// Chats and people Telegram finds by name: the user's own first, then public ones. Empty
/// when the search fails; the loaded chats still answer.
async fn search_telegram(client: &TgClient, query: &str) -> Vec<ChatView> {
    let q = query.trim().trim_start_matches('@');
    if q.chars().count() < 2 {
        return Vec::new();
    }
    let found = client
        .invoke(&functions::contacts::Search {
            broadcasts: false,
            bots: false,
            q: q.to_owned(),
            limit: 50,
        })
        .await;
    let Ok(enums::contacts::Found::Found(found)) = found else {
        return Vec::new();
    };
    let entities = tg_client::messages::entity_map(&found.users, &found.chats);
    found
        .my_results
        .iter()
        .chain(&found.results)
        .filter_map(tg_client::messages::marked_peer_id)
        .filter_map(|id| {
            let entity = entities.get(&id)?;
            Some(chat_view(entity, id, display_name(entity)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: i64, title: &str, username: Option<&str>) -> ChatView {
        ChatView {
            id,
            title: title.to_owned(),
            kind: "user",
            username: username.map(str::to_owned),
        }
    }

    #[test]
    fn search_text_matches_names_usernames_and_ids() {
        let c = chat(-100_123, "Family Trip", Some("TripPlanner"));
        for q in ["trip", "FAMILY", "@tripplan", "planner", "-100123", " ", ""] {
            assert!(matches(&c, q), "{q}");
        }
        for q in ["work", "123", "@familytrip"] {
            assert!(!matches(&c, q), "{q}");
        }
    }

    #[test]
    fn pages_say_whether_more_follow() {
        let loaded: Vec<_> = (1..=5).map(|i| chat(i, "c", None)).collect();
        let page = page_of(&loaded, 0, 2, false);
        assert_eq!(page.chats.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2]);
        assert!(page.more);
        let page = page_of(&loaded, 4, 2, true);
        assert_eq!(page.chats.iter().map(|c| c.id).collect::<Vec<_>>(), [5]);
        assert!(!page.more);
        let page = page_of(&loaded, 2, 2, true);
        assert!(page.more);
        assert_eq!(page_of(&loaded, 9, 2, true).chats, []);
    }

    #[test]
    fn search_results_put_loaded_chats_first_without_repeats() {
        let loaded = vec![chat(1, "Anna", None), chat(2, "Bob", None)];
        let found = vec![chat(3, "Anna Old", None), chat(1, "Anna", None)];
        let page = merge(&loaded, "ann", found);
        assert_eq!(page.chats.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 3]);
        assert!(!page.more);
    }
}
