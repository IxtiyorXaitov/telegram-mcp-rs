//! Story tools: reading stories and their media, posting, editing, pinning and deleting
//! them, their viewers and reactions, and read state.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};
use tg_client::{Entity, ResolveError};
use tg_core::format::person_name;
use tg_core::ids::CHANNEL_MARK;
use tg_core::json as jsonfmt;
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::{DEFAULT_MAX_LENGTH, sanitize_name, sanitize_user_content};
use tg_core::strconv;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::{enums, functions, types};

use super::chats::{chat_marked_id, chat_title};
use super::media::caption::{CaptionFormat, caption_format, render_caption};
use super::media::transfer::random_long;
use super::media::{
    Output, entity_noforwards, files, input_peer_of, message_downloadable, save_download,
    story_file_kind, unique_hex, unix_now, upload_story_media,
};
use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, validate_target,
    with_account,
};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_stories", get_stories)?;
    reg.register("get_story", get_story)?;
    reg.register("download_story_media", download_story_media)?;
    reg.register("post_story", post_story)?;
    reg.register("edit_story", edit_story)?;
    reg.register("delete_stories", delete_stories)?;
    reg.register("pin_stories", pin_stories)?;
    reg.register("get_story_viewers", get_story_viewers)?;
    reg.register("react_to_story", react_to_story)?;
    reg.register("mark_stories_read", mark_stories_read)?;
    Ok(())
}

/// The argument that names whose stories a tool reads or changes.
const PEER: &str = "peer";

/// The most items one page may ask for.
const MAX_PAGE: i64 = 100;

/// The error for an answer of a kind this build does not know.
fn unexpected() -> ResolveError {
    ResolveError::NotFound("Error: Telegram sent an answer of an unexpected kind.".into())
}

// ---------------------------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------------------------

/// One story id argument as a TL `int`.
fn story_id(value: i64, name: &str) -> Result<i32, String> {
    i32::try_from(value)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| format!("Error: {name} must be a positive story ID, got {value}."))
}

/// A list of story ids: not empty, every id positive, duplicates dropped (order kept).
fn story_id_list(values: &[i64], name: &str) -> Result<Vec<i32>, String> {
    if values.is_empty() {
        return Err(format!("Error: {name} must list at least one story ID."));
    }
    let mut out = Vec::with_capacity(values.len());
    for &v in values {
        let id = story_id(v, name)?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// A page size between 1 and [`MAX_PAGE`].
fn page_limit(value: i64) -> Result<i32, String> {
    if (1..=MAX_PAGE).contains(&value) {
        Ok(i32::try_from(value).unwrap_or(1))
    } else {
        Err(format!(
            "Error: limit must be between 1 and {MAX_PAGE}, got {value}."
        ))
    }
}

/// Which stories `get_stories` lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// Active stories: of one peer, or the feed of everyone followed.
    Active,
    /// Stories kept on the profile.
    Pinned,
    /// The story archive.
    Archive,
}

impl Source {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "pinned" => Some(Self::Pinned),
            "archive" => Some(Self::Archive),
            _ => None,
        }
    }
}

/// Who may see a story.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Audience {
    Everyone,
    Contacts,
    CloseFriends,
    Selected,
}

impl Audience {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "everyone" => Some(Self::Everyone),
            "contacts" => Some(Self::Contacts),
            "close_friends" => Some(Self::CloseFriends),
            "selected" => Some(Self::Selected),
            _ => None,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Everyone => "everyone",
            Self::Contacts => "contacts",
            Self::CloseFriends => "close_friends",
            Self::Selected => "selected",
        }
    }
}

/// Checks which user lists go with an audience: `selected` needs `allow_users`;
/// `everyone` and `contacts` take `disallow_users` as exceptions; `close_friends` takes none.
fn check_audience(audience: Audience, allow: usize, disallow: usize) -> Result<(), String> {
    match audience {
        Audience::Selected if allow == 0 => Err(
            "Error: privacy='selected' needs allow_users: the users who may see the story.".into(),
        ),
        Audience::Selected if disallow > 0 => Err(
            "Error: disallow_users applies to privacy='everyone' or 'contacts', not 'selected'."
                .into(),
        ),
        Audience::Everyone | Audience::Contacts | Audience::CloseFriends if allow > 0 => {
            Err("Error: allow_users applies to privacy='selected' only.".into())
        }
        Audience::CloseFriends if disallow > 0 => Err(
            "Error: disallow_users applies to privacy='everyone' or 'contacts', not \
             'close_friends'."
                .into(),
        ),
        _ => Ok(()),
    }
}

/// The privacy rules of an audience, with the resolved users of `allow_users` and
/// `disallow_users` (see [`check_audience`]).
fn privacy_rules(
    audience: Audience,
    allow: Vec<enums::InputUser>,
    disallow: Vec<enums::InputUser>,
) -> Vec<enums::InputPrivacyRule> {
    use enums::InputPrivacyRule as R;
    let mut rules = match audience {
        Audience::Everyone => vec![R::InputPrivacyValueAllowAll],
        Audience::Contacts => vec![R::InputPrivacyValueAllowContacts],
        Audience::CloseFriends => vec![R::InputPrivacyValueAllowCloseFriends],
        Audience::Selected => vec![R::InputPrivacyValueAllowUsers(Box::new(
            types::InputPrivacyValueAllowUsers { users: allow },
        ))],
    };
    if !disallow.is_empty() && matches!(audience, Audience::Everyone | Audience::Contacts) {
        rules.push(R::InputPrivacyValueDisallowUsers(Box::new(
            types::InputPrivacyValueDisallowUsers { users: disallow },
        )));
    }
    rules
}

/// The `period` argument (hours) as the `period` field of `stories.sendStory` (seconds):
/// `None` for the default 24 hours.
fn period_seconds(hours: i64) -> Result<Option<i32>, String> {
    match hours {
        24 => Ok(None),
        6 | 12 | 48 => Ok(Some(i32::try_from(hours * 3600).unwrap_or(86_400))),
        other => Err(format!(
            "Error: period must be 6, 12, 24 or 48 hours, got {other}."
        )),
    }
}

/// The `emoji` argument as a reaction: a standard emoji, `custom:<document id>`, or empty
/// to remove the reaction.
fn parse_reaction(emoji: &str) -> Result<enums::Reaction, String> {
    if emoji.is_empty() {
        return Ok(enums::Reaction::Empty);
    }
    if let Some(document_id) = emoji.strip_prefix("custom:") {
        let id = (document_id.is_ascii() && strconv::is_digit_str(document_id))
            .then(|| document_id.parse::<i64>().ok())
            .flatten()
            .filter(|&id| id > 0);
        return id
            .map(|document_id| {
                enums::Reaction::CustomEmoji(Box::new(types::ReactionCustomEmoji { document_id }))
            })
            .ok_or_else(|| {
                "Error: Invalid custom reaction. Use custom:<positive document ID>.".into()
            });
    }
    Ok(enums::Reaction::Emoji(Box::new(types::ReactionEmoji {
        emoticon: emoji.to_owned(),
    })))
}

/// The privacy arguments of `post_story` and `edit_story`.
#[derive(Debug)]
struct PrivacyArgs {
    audience: Audience,
    allow: Vec<Value>,
    disallow: Vec<Value>,
}

/// Reads `privacy`, `allow_users` and `disallow_users`; `Ok(None)` when `privacy` is absent
/// (only `edit_story` allows that).
fn privacy_args(args: &Args) -> Result<Option<PrivacyArgs>, String> {
    let list = |name: &str| match args.raw(name) {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let (allow, disallow) = (list("allow_users"), list("disallow_users"));
    let Some(Value::String(privacy)) = args.raw("privacy") else {
        if allow.is_empty() && disallow.is_empty() {
            return Ok(None);
        }
        return Err("Error: allow_users and disallow_users need privacy.".into());
    };
    let Some(audience) = Audience::parse(privacy) else {
        return Err(format!(
            "Error: privacy must be everyone, contacts, close_friends or selected, got \
             '{privacy}'."
        ));
    };
    check_audience(audience, allow.len(), disallow.len())?;
    Ok(Some(PrivacyArgs {
        audience,
        allow,
        disallow,
    }))
}

/// The caption arguments: the text and how it is formatted; `None` when `caption` is absent.
fn caption_args(args: &Args) -> Result<Option<(String, CaptionFormat)>, String> {
    let caption: Option<String> = args
        .raw("caption")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let parse_mode = args.raw("parse_mode").and_then(Value::as_str);
    let emojis = args.raw("custom_emojis").filter(|v| !v.is_null());
    let format = caption_format(caption.as_deref(), parse_mode, emojis)?;
    Ok(caption.map(|c| (c, format)))
}

// ---------------------------------------------------------------------------------------------
// Peers
// ---------------------------------------------------------------------------------------------

/// Checks the `peer` argument against the chat policy; `Ok(None)` is the own profile.
async fn check_peer(
    app: &App,
    acc: &Account,
    tool: &str,
    args: &Args,
    action: PolicyAction,
) -> Result<Option<Target>, String> {
    match args.raw(PEER) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => validate_target(app, Some(acc), tool, PEER, value, action)
            .await
            .map(Some),
    }
}

/// Checks every entry of a user list argument (`allow_users`, `disallow_users`).
async fn check_users(
    app: &App,
    acc: &Account,
    tool: &str,
    param: &str,
    items: &[Value],
) -> Result<Vec<Target>, String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(validate_target(app, Some(acc), tool, param, item, PolicyAction::Write).await?);
    }
    Ok(out)
}

/// Whose stories a call is about, resolved.
struct Owner {
    input: enums::InputPeer,
    entity: Option<Entity>,
    label: String,
}

impl Owner {
    /// The own profile.
    fn me() -> Self {
        Self {
            input: enums::InputPeer::InputPeerSelf,
            entity: None,
            label: "your profile".into(),
        }
    }

    /// Whether the stories are the account's own.
    fn is_me(&self) -> bool {
        match &self.entity {
            None => true,
            Some(Entity::User(u)) => u.is_self,
            Some(Entity::Chat(_)) => false,
        }
    }

    /// The JSON shown for the owner.
    fn record(&self) -> Value {
        self.entity
            .as_ref()
            .map_or_else(|| json!("me"), entity_record)
    }
}

async fn resolve_owner(acc: &Account, target: Option<&Target>) -> Result<Owner, ResolveError> {
    let Some(target) = target else {
        return Ok(Owner::me());
    };
    let entity = resolve_entity(acc, target).await?;
    let input = input_peer_of(acc, &entity).await?;
    Ok(Owner {
        input,
        entity: Some(entity),
        label: target.to_string(),
    })
}

/// Resolves the users of a privacy list; `Err` is the reply.
async fn privacy_users(
    acc: &Account,
    tool: &str,
    targets: &[Target],
) -> Result<Vec<enums::InputUser>, String> {
    let mut users = Vec::with_capacity(targets.len());
    for target in targets {
        let entity = resolve_entity(acc, target)
            .await
            .map_err(|e| error_reply(tool, &e))?;
        let user = match &entity {
            Entity::User(_) => entity
                .input_peer()
                .as_ref()
                .and_then(tg_client::entity::input_user_of),
            Entity::Chat(_) => None,
        };
        users.push(user.ok_or_else(|| {
            format!("Error: {target} is not a user; privacy lists take users only.")
        })?);
    }
    Ok(users)
}

/// The marked id of a peer.
fn peer_marked_id(peer: &enums::Peer) -> i64 {
    match peer {
        enums::Peer::User(u) => u.user_id,
        enums::Peer::Chat(c) => c.chat_id.saturating_neg(),
        enums::Peer::Channel(c) => (-CHANNEL_MARK).saturating_sub(c.channel_id),
        _ => 0,
    }
}

/// The JSON of a user or chat: marked id, type, name and username.
fn entity_record(entity: &Entity) -> Value {
    let mut out = Map::new();
    match entity {
        Entity::User(u) => {
            out.insert("id".into(), json!(u.id));
            out.insert("type".into(), json!(if u.bot { "bot" } else { "user" }));
            let name = person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted);
            out.insert("name".into(), json!(sanitize_name(&name)));
            if let Some(username) = u.username.as_deref() {
                out.insert("username".into(), json!(username));
            }
        }
        Entity::Chat(c) => {
            out.insert("id".into(), json!(chat_marked_id(c)));
            let kind = match c {
                enums::Chat::Channel(ch) if ch.broadcast => "channel",
                _ => "group",
            };
            out.insert("type".into(), json!(kind));
            out.insert(
                "name".into(),
                json!(sanitize_name(chat_title(c).unwrap_or(""))),
            );
            if let enums::Chat::Channel(ch) = c
                && let Some(username) = ch.username.as_deref()
            {
                out.insert("username".into(), json!(username));
            }
        }
    }
    Value::Object(out)
}

/// The users and chats that came with an answer, to name the peers in it.
struct Peers<'a> {
    users: &'a [enums::User],
    chats: &'a [enums::Chat],
}

impl Peers<'_> {
    fn entity(&self, peer: &enums::Peer) -> Option<Entity> {
        match peer {
            enums::Peer::User(p) => self.users.iter().find_map(|u| match u {
                enums::User::User(u) if u.id == p.user_id => Some(Entity::User(u.clone())),
                _ => None,
            }),
            enums::Peer::Chat(_) | enums::Peer::Channel(_) => {
                let wanted = peer_marked_id(peer);
                self.chats
                    .iter()
                    .find(|c| chat_marked_id(c) == wanted)
                    .map(|c| Entity::Chat(c.clone()))
            }
            _ => None,
        }
    }

    /// The JSON of a peer; only its id when the answer did not include it.
    fn record(&self, peer: &enums::Peer) -> Value {
        self.entity(peer).map_or_else(
            || json!({ "id": peer_marked_id(peer) }),
            |e| entity_record(&e),
        )
    }

    /// Whether the chat policy hides a peer from the results.
    fn hidden(&self, app: &App, peer: &enums::Peer) -> bool {
        let policy = &app.policy;
        if !policy.has_chat_policy() {
            return false;
        }
        let core = self.entity(peer).map(|e| core_entity(&e));
        !policy.is_allowed(
            Some(ChatIdent::Int(peer_marked_id(peer))),
            core.as_ref(),
            PolicyAction::Read,
        )
    }

    /// Whether the blocklist names a peer.
    fn blocked(&self, app: &App, peer: &enums::Peer) -> bool {
        let core = self.entity(peer).map(|e| core_entity(&e));
        app.policy
            .is_blocked(Some(ChatIdent::Int(peer_marked_id(peer))), core.as_ref())
    }
}

// ---------------------------------------------------------------------------------------------
// Story records
// ---------------------------------------------------------------------------------------------

fn iso(unix: i32) -> Value {
    json!(isoformat_utc(i64::from(unix)))
}

/// A reaction as text: the emoji, `custom:<document id>`, `paid`, or `null`.
fn reaction_text(r: &enums::Reaction) -> Value {
    match r {
        enums::Reaction::Emoji(e) => json!(sanitize_user_content(Some(&e.emoticon), 64, true)),
        enums::Reaction::CustomEmoji(c) => json!(format!("custom:{}", c.document_id)),
        enums::Reaction::Paid => json!("paid"),
        _ => Value::Null,
    }
}

/// The kind and size of a story's media: `photo`, `video` (with its duration in seconds),
/// `live_stream`, or `other`.
fn story_media_record(media: &enums::MessageMedia) -> Value {
    match media {
        enums::MessageMedia::Photo(p) => match &p.photo {
            Some(enums::Photo::Photo(photo)) => {
                let (w, h) = photo
                    .sizes
                    .iter()
                    .filter_map(|s| match s {
                        enums::PhotoSize::PhotoSize(s) => Some((s.w, s.h)),
                        enums::PhotoSize::Progressive(s) => Some((s.w, s.h)),
                        _ => None,
                    })
                    .max_by_key(|&(w, h)| i64::from(w) * i64::from(h))
                    .unwrap_or_default();
                json!({ "type": "photo", "width": w, "height": h })
            }
            _ => json!({ "type": "photo", "available": false }),
        },
        enums::MessageMedia::Document(d) => match &d.document {
            Some(enums::Document::Document(doc)) => {
                let video = doc.attributes.iter().find_map(|a| match a {
                    enums::DocumentAttribute::Video(v) => Some(v),
                    _ => None,
                });
                let mut out = Map::new();
                out.insert(
                    "type".into(),
                    json!(if video.is_some() { "video" } else { "file" }),
                );
                if let Some(v) = video {
                    out.insert("duration".into(), json!(v.duration));
                    out.insert("width".into(), json!(v.w));
                    out.insert("height".into(), json!(v.h));
                }
                out.insert("mime_type".into(), json!(doc.mime_type));
                out.insert("size".into(), json!(doc.size));
                Value::Object(out)
            }
            _ => json!({ "type": "video", "available": false }),
        },
        enums::MessageMedia::VideoStream(_) => json!({ "type": "live_stream" }),
        _ => json!({ "type": "other" }),
    }
}

/// Who may see a story: the audience from its flags (or, for own stories, its rules) and
/// the user exceptions when the rules are known.
fn story_privacy_record(s: &types::StoryItem) -> Value {
    use enums::PrivacyRule as P;
    let mut audience = if s.public {
        Some("everyone")
    } else if s.close_friends {
        Some("close_friends")
    } else if s.selected_contacts {
        Some("selected")
    } else if s.contacts {
        Some("contacts")
    } else {
        None
    };
    let mut out = Map::new();
    if let Some(rules) = &s.privacy {
        let (mut allow, mut disallow) = (Vec::new(), Vec::new());
        for rule in rules {
            match rule {
                P::PrivacyValueAllowAll => {
                    audience.get_or_insert("everyone");
                }
                P::PrivacyValueAllowContacts => {
                    audience.get_or_insert("contacts");
                }
                P::PrivacyValueAllowCloseFriends => {
                    audience.get_or_insert("close_friends");
                }
                P::PrivacyValueAllowUsers(r) => {
                    audience.get_or_insert("selected");
                    allow.extend(r.users.iter().copied());
                }
                P::PrivacyValueDisallowUsers(r) => disallow.extend(r.users.iter().copied()),
                _ => {}
            }
        }
        if !allow.is_empty() {
            out.insert("allow_users".into(), json!(allow));
        }
        if !disallow.is_empty() {
            out.insert("disallow_users".into(), json!(disallow));
        }
    }
    out.insert("audience".into(), json!(audience.unwrap_or("unknown")));
    Value::Object(out)
}

/// The view counters of a story, when Telegram sent them.
fn story_views_record(views: &enums::StoryViews) -> Value {
    let enums::StoryViews::StoryViews(v) = views else {
        return json!({});
    };
    let mut out = Map::new();
    out.insert("views".into(), json!(v.views_count));
    if let Some(n) = v.forwards_count {
        out.insert("forwards".into(), json!(n));
    }
    if let Some(n) = v.reactions_count {
        out.insert("reactions".into(), json!(n));
    }
    if let Some(list) = &v.reactions {
        let counts: Vec<Value> = list
            .iter()
            .filter_map(|r| match r {
                enums::ReactionCount::ReactionCount(r) => {
                    Some(json!({ "reaction": reaction_text(&r.reaction), "count": r.count }))
                }
                _ => None,
            })
            .collect();
        out.insert("reaction_counts".into(), Value::Array(counts));
    }
    if let Some(ids) = &v.recent_viewers {
        out.insert("recent_viewers".into(), json!(ids));
    }
    Value::Object(out)
}

/// One story as JSON. `max_read_id` is the newest story of the peer already seen, when known;
/// without it `seen` is `null`.
fn story_record(item: &enums::StoryItem, peers: &Peers<'_>, max_read_id: Option<i32>) -> Value {
    let seen = |id: i32| max_read_id.map_or(Value::Null, |max| json!(id <= max));
    let s = match item {
        enums::StoryItem::StoryItem(s) => s,
        enums::StoryItem::Skipped(s) => {
            return json!({
                "id": s.id,
                "date": iso(s.date),
                "expires": iso(s.expire_date),
                "skipped": true,
                "close_friends": s.close_friends,
                "live": s.live,
                "seen": seen(s.id),
            });
        }
        enums::StoryItem::Deleted(s) => return json!({ "id": s.id, "deleted": true }),
        _ => return json!({ "id": null, "unknown": true }),
    };
    let mut out = Map::new();
    out.insert("id".into(), json!(s.id));
    out.insert("date".into(), iso(s.date));
    out.insert("expires".into(), iso(s.expire_date));
    if let Some(from) = &s.from_id {
        out.insert("author".into(), peers.record(from));
    }
    if let Some(enums::StoryFwdHeader::StoryFwdHeader(f)) = &s.fwd_from {
        let mut fwd = Map::new();
        if let Some(from) = &f.from {
            fwd.insert("peer".into(), peers.record(from));
        }
        if let Some(name) = f.from_name.as_deref() {
            fwd.insert("name".into(), json!(sanitize_name(name)));
        }
        if let Some(id) = f.story_id {
            fwd.insert("story_id".into(), json!(id));
        }
        out.insert("reposted_from".into(), Value::Object(fwd));
    }
    let caption = s
        .caption
        .as_deref()
        .filter(|c| !c.is_empty())
        .map_or(Value::Null, |c| {
            json!(sanitize_user_content(Some(c), DEFAULT_MAX_LENGTH, true))
        });
    out.insert("caption".into(), caption);
    out.insert("media".into(), story_media_record(&s.media));
    out.insert("privacy".into(), story_privacy_record(s));
    out.insert("pinned".into(), json!(s.pinned));
    out.insert("edited".into(), json!(s.edited));
    out.insert("protected".into(), json!(s.noforwards));
    out.insert("own".into(), json!(s.out));
    if let Some(views) = &s.views {
        out.insert("views".into(), story_views_record(views));
    }
    if let Some(r) = &s.sent_reaction {
        out.insert("your_reaction".into(), reaction_text(r));
    }
    let seen = if s.out { Value::Null } else { seen(s.id) };
    out.insert("seen".into(), seen);
    Value::Object(out)
}

fn story_item_id(item: &enums::StoryItem) -> i32 {
    match item {
        enums::StoryItem::StoryItem(s) => s.id,
        enums::StoryItem::Skipped(s) => s.id,
        enums::StoryItem::Deleted(s) => s.id,
        _ => 0,
    }
}

/// The id of the story a `stories.sendStory` answer reports for `random_id`.
fn posted_story_id(updates: &enums::Updates, random_id: i64) -> Option<i32> {
    let list: &[enums::Update] = match updates {
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => return None,
    };
    list.iter()
        .find_map(|u| match u {
            enums::Update::StoryID(u) if u.random_id == random_id => Some(u.id),
            _ => None,
        })
        .or_else(|| {
            list.iter().find_map(|u| match u {
                enums::Update::Story(u) => match &u.story {
                    enums::StoryItem::StoryItem(s) => Some(s.id),
                    _ => None,
                },
                _ => None,
            })
        })
}

/// The newest story of a peer the account has seen; `None` for the own profile or when
/// Telegram does not say.
async fn max_read_id(acc: &Account, owner: &Owner) -> Option<i32> {
    if owner.is_me() {
        return None;
    }
    let req = functions::stories::GetPeerStories {
        peer: owner.input.clone(),
    };
    match acc.client.invoke(&req).await {
        Ok(enums::stories::PeerStories::PeerStories(p)) => match &p.stories {
            enums::PeerStories::PeerStories(p) => Some(p.max_read_id.unwrap_or(0)),
            _ => None,
        },
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// get_stories / get_story
// ---------------------------------------------------------------------------------------------

/// The arguments of `get_stories` after checking.
#[derive(Debug)]
struct ListArgs {
    source: Source,
    hidden: bool,
    state: Option<String>,
    offset_id: i32,
    limit: i32,
}

fn list_args(args: &Args) -> Result<ListArgs, String> {
    let source = args
        .raw("source")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let Some(source) = Source::parse(source) else {
        return Err(format!(
            "Error: source must be active, pinned or archive, got '{source}'."
        ));
    };
    let hidden = args.raw("hidden").and_then(Value::as_bool).unwrap_or(false);
    let state = args
        .raw("state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let feed = source == Source::Active && args.is_null(PEER);
    if !feed && (hidden || state.is_some()) {
        return Err(
            "Error: hidden and state apply to the feed only (source='active' without peer).".into(),
        );
    }
    let offset_id = args.raw("offset_id").and_then(Value::as_i64).unwrap_or(0);
    let offset_id = i32::try_from(offset_id)
        .ok()
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("Error: offset_id must be 0 or a story ID, got {offset_id}."))?;
    let limit = page_limit(args.raw("limit").and_then(Value::as_i64).unwrap_or(20))?;
    Ok(ListArgs {
        source,
        hidden,
        state,
        offset_id,
        limit,
    })
}

/// The `stories.getAllStories` request of the feed: the next page when a state is given.
fn all_stories_request(hidden: bool, state: Option<String>) -> functions::stories::GetAllStories {
    functions::stories::GetAllStories {
        next: state.is_some(),
        hidden,
        state,
    }
}

/// The feed page as JSON; peers the chat policy hides are left out and counted.
fn feed_record(app: &App, answer: &enums::stories::AllStories, hidden: bool) -> Value {
    let all = match answer {
        enums::stories::AllStories::AllStories(a) => a,
        enums::stories::AllStories::NotModified(n) => {
            return json!({
                "source": "feed",
                "hidden": hidden,
                "modified": false,
                "has_more": false,
                "state": n.state,
                "peers": [],
            });
        }
        _ => return json!({ "source": "feed", "hidden": hidden, "peers": [] }),
    };
    let peers = Peers {
        users: &all.users,
        chats: &all.chats,
    };
    let mut items = Vec::with_capacity(all.peer_stories.len());
    let mut skipped = 0u32;
    for ps in &all.peer_stories {
        let enums::PeerStories::PeerStories(ps) = ps else {
            continue;
        };
        if peers.hidden(app, &ps.peer) {
            skipped += 1;
            continue;
        }
        let max_read = Some(ps.max_read_id.unwrap_or(0));
        let stories: Vec<Value> = ps
            .stories
            .iter()
            .map(|s| story_record(s, &peers, max_read))
            .collect();
        items.push(json!({
            "peer": peers.record(&ps.peer),
            "max_read_id": ps.max_read_id,
            "stories": stories,
        }));
    }
    json!({
        "source": "feed",
        "hidden": hidden,
        "count": all.count,
        "has_more": all.has_more,
        "state": all.state,
        "peers": items,
        "privacy_skipped": skipped,
    })
}

/// A list of stories (`stories.stories`) as JSON.
fn stories_record(
    source: &str,
    owner: &Owner,
    answer: &types::stories::Stories,
    max_read: Option<i32>,
    limit: Option<i32>,
) -> Value {
    let peers = Peers {
        users: &answer.users,
        chats: &answer.chats,
    };
    let stories: Vec<Value> = answer
        .stories
        .iter()
        .map(|s| story_record(s, &peers, max_read))
        .collect();
    let next_offset_id = limit
        .filter(|l| usize::try_from(*l).is_ok_and(|l| answer.stories.len() >= l))
        .and_then(|_| answer.stories.last().map(story_item_id));
    let mut out = Map::new();
    out.insert("source".into(), json!(source));
    out.insert("peer".into(), owner.record());
    out.insert("count".into(), json!(answer.count));
    out.insert("stories".into(), Value::Array(stories));
    if let Some(top) = &answer.pinned_to_top {
        out.insert("pinned_to_top".into(), json!(top));
    }
    if limit.is_some() {
        out.insert("next_offset_id".into(), json!(next_offset_id));
    }
    Value::Object(out)
}

async fn get_stories(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_stories";
    let app = ctx.state();
    let list = match list_args(&args) {
        Ok(l) => l,
        Err(text) => return Ok(text),
    };
    let (args, list) = (&args, &list);
    Box::pin(with_account(
        app,
        account_arg(args),
        true,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Read).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                if list.source == Source::Active && target.is_none() {
                    let req = all_stories_request(list.hidden, list.state.clone());
                    let answer = acc.client.invoke(&req).await?;
                    return Ok(feed_record(app, &answer, list.hidden));
                }
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                let value = match list.source {
                    Source::Active => {
                        let req = functions::stories::GetPeerStories {
                            peer: owner.input.clone(),
                        };
                        let enums::stories::PeerStories::PeerStories(answer) =
                            acc.client.invoke(&req).await?
                        else {
                            return Err(unexpected());
                        };
                        let enums::PeerStories::PeerStories(ps) = &answer.stories else {
                            return Err(unexpected());
                        };
                        let peers = Peers {
                            users: &answer.users,
                            chats: &answer.chats,
                        };
                        let max_read = (!owner.is_me()).then_some(ps.max_read_id.unwrap_or(0));
                        let stories: Vec<Value> = ps
                            .stories
                            .iter()
                            .map(|s| story_record(s, &peers, max_read))
                            .collect();
                        json!({
                            "source": "active",
                            "peer": peers.record(&ps.peer),
                            "max_read_id": ps.max_read_id,
                            "stories": stories,
                        })
                    }
                    Source::Pinned => {
                        let req = functions::stories::GetPinnedStories {
                            peer: owner.input.clone(),
                            offset_id: list.offset_id,
                            limit: list.limit,
                        };
                        let enums::stories::Stories::Stories(answer) =
                            acc.client.invoke(&req).await?
                        else {
                            return Err(unexpected());
                        };
                        let max_read = max_read_id(&acc, &owner).await;
                        stories_record("pinned", &owner, &answer, max_read, Some(list.limit))
                    }
                    Source::Archive => {
                        let req = functions::stories::GetStoriesArchive {
                            peer: owner.input.clone(),
                            offset_id: list.offset_id,
                            limit: list.limit,
                        };
                        let enums::stories::Stories::Stories(answer) =
                            acc.client.invoke(&req).await?
                        else {
                            return Err(unexpected());
                        };
                        stories_record("archive", &owner, &answer, None, Some(list.limit))
                    }
                };
                Ok::<_, ResolveError>(value)
            };
            Ok(match run.await {
                Ok(value) => jsonfmt::dumps_indent2(&value).unwrap_or_default(),
                Err(e) => error_reply(TOOL, &e),
            })
        },
    ))
    .await
}

async fn get_story(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_story";
    let app = ctx.state();
    let raw: Vec<i64> = args.get("story_ids")?;
    let ids = match story_id_list(&raw, "story_ids") {
        Ok(ids) => ids,
        Err(text) => return Ok(text),
    };
    let (args, ids) = (&args, &ids);
    Box::pin(with_account(
        app,
        account_arg(args),
        true,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Read).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                let req = functions::stories::GetStoriesByID {
                    peer: owner.input.clone(),
                    id: ids.clone(),
                };
                let enums::stories::Stories::Stories(answer) = acc.client.invoke(&req).await?
                else {
                    return Err(unexpected());
                };
                let max_read = max_read_id(&acc, &owner).await;
                let mut value = stories_record("by_id", &owner, &answer, max_read, None);
                let found: Vec<i32> = answer.stories.iter().map(story_item_id).collect();
                let missing: Vec<i32> =
                    ids.iter().copied().filter(|i| !found.contains(i)).collect();
                if let Some(m) = value.as_object_mut() {
                    m.remove("source");
                    m.insert("missing".into(), json!(missing));
                }
                Ok::<_, ResolveError>(value)
            };
            Ok(match run.await {
                Ok(value) => jsonfmt::dumps_indent2(&value).unwrap_or_default(),
                Err(e) => error_reply(TOOL, &e),
            })
        },
    ))
    .await
}

// ---------------------------------------------------------------------------------------------
// download_story_media
// ---------------------------------------------------------------------------------------------

/// One story by id; `None` when Telegram does not return it.
async fn fetch_story(
    acc: &Account,
    owner: &Owner,
    id: i32,
) -> Result<Option<types::StoryItem>, ResolveError> {
    let req = functions::stories::GetStoriesByID {
        peer: owner.input.clone(),
        id: vec![id],
    };
    let enums::stories::Stories::Stories(answer) = acc.client.invoke(&req).await? else {
        return Err(unexpected());
    };
    Ok(answer.stories.into_iter().find_map(|s| match s {
        enums::StoryItem::StoryItem(s) if s.id == id => Some(*s),
        _ => None,
    }))
}

async fn download_story_media(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "download_story_media";
    let app = ctx.state();
    let raw_id: i64 = args.get("story_id")?;
    let id = match story_id(raw_id, "story_id") {
        Ok(id) => id,
        Err(text) => return Ok(text),
    };
    let file_path: Option<String> = args.get("file_path")?;
    let include_metadata: bool = args.get("include_metadata")?;
    let overwrite = args
        .raw("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (ctx, args, file_path) = (&ctx, &args, &file_path);
    Box::pin(with_account(
        app,
        account_arg(args),
        false,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                if owner.entity.as_ref().is_some_and(entity_noforwards) {
                    return Ok(
                        "Error: Saving media from this Telegram chat is restricted.".to_owned()
                    );
                }
                let Some(story) = fetch_story(&acc, &owner, id).await? else {
                    return Ok(format!(
                        "Error: Story {id} of {} was not found.",
                        owner.label
                    ));
                };
                if story.noforwards && !story.out {
                    return Ok("Error: Saving this story's media is restricted.".to_owned());
                }
                let who = target
                    .as_ref()
                    .map_or_else(|| "me".to_owned(), Target::to_string);
                let default_name =
                    format!("telegram_story_{who}_{id}_{}_{}", unix_now(), unique_hex());
                let failed =
                    format!("Error: Download failed for story {id}: it has no photo or video.");

                let output = Output {
                    file_path: file_path.as_deref(),
                    include_metadata,
                    overwrite,
                };
                let media = message_downloadable(&story.media);
                save_download(ctx, &acc, media, &output, &default_name, &failed, TOOL).await
            };
            Ok(run.await.unwrap_or_else(|e| error_reply(TOOL, &e)))
        },
    ))
    .await
}

// ---------------------------------------------------------------------------------------------
// post_story / edit_story
// ---------------------------------------------------------------------------------------------

/// The options of `post_story` besides its media and caption.
#[derive(Debug, Clone, Copy, Default)]
struct PostOpts {
    pinned: bool,
    protect_content: bool,
    period: Option<i32>,
}

/// The `stories.sendStory` request.
fn send_story_request(
    peer: enums::InputPeer,
    media: enums::InputMedia,
    caption: Option<(String, Vec<enums::MessageEntity>)>,
    privacy_rules: Vec<enums::InputPrivacyRule>,
    opts: PostOpts,
    random_id: i64,
) -> functions::stories::SendStory {
    let (caption, entities) = match caption {
        Some((text, entities)) => (Some(text), Some(entities)),
        None => (None, None),
    };
    functions::stories::SendStory {
        pinned: opts.pinned,
        noforwards: opts.protect_content,
        fwd_modified: false,
        peer,
        media,
        media_areas: None,
        caption,
        entities,
        privacy_rules,
        random_id,
        period: opts.period,
        fwd_from_id: None,
        fwd_from_story: None,
        albums: None,
        music: None,
    }
}

/// The `stories.editStory` request; only the parts given change.
fn edit_story_request(
    peer: enums::InputPeer,
    id: i32,
    media: Option<enums::InputMedia>,
    caption: Option<(String, Vec<enums::MessageEntity>)>,
    privacy_rules: Option<Vec<enums::InputPrivacyRule>>,
) -> functions::stories::EditStory {
    let (caption, entities) = match caption {
        Some((text, entities)) => (Some(text), Some(entities)),
        None => (None, None),
    };
    functions::stories::EditStory {
        peer,
        id,
        media,
        media_areas: None,
        caption,
        entities,
        privacy_rules,
        music: None,
    }
}

/// Checks a story file: under the allowed roots, and a photo or a video.
async fn story_file(
    ctx: &ToolContext<App>,
    raw: &str,
    tool: &str,
) -> Result<std::path::PathBuf, String> {
    let path = files::readable(ctx, raw, tool).await?;
    if story_file_kind(&path).is_none() {
        return Err(format!(
            "Error: A story takes a photo (.jpg, .png) or a video (.mp4); {} is neither.",
            path.display()
        ));
    }
    Ok(path)
}

/// The privacy rules for a story of `owner`; `Err` is the reply. Channel stories are always
/// public.
async fn resolve_privacy(
    app: &App,
    acc: &Account,
    tool: &str,
    owner: &Owner,
    privacy: &PrivacyArgs,
) -> Result<Vec<enums::InputPrivacyRule>, String> {
    if matches!(owner.entity, Some(Entity::Chat(_))) && privacy.audience != Audience::Everyone {
        return Err(
            "Error: Channel stories are always public; use privacy='everyone' for a channel."
                .into(),
        );
    }
    let allow = check_users(app, acc, tool, "allow_users", &privacy.allow).await?;
    let disallow = check_users(app, acc, tool, "disallow_users", &privacy.disallow).await?;
    let allow = privacy_users(acc, tool, &allow).await?;
    let disallow = privacy_users(acc, tool, &disallow).await?;
    Ok(privacy_rules(privacy.audience, allow, disallow))
}

/// Renders a caption with the formatting options of `send_file`.
async fn rendered_caption(
    acc: &Account,
    caption: Option<&(String, CaptionFormat)>,
) -> Result<Option<(String, Vec<enums::MessageEntity>)>, ResolveError> {
    match caption {
        Some((text, format)) => render_caption(&acc.client, text, format).await.map(Some),
        None => Ok(None),
    }
}

async fn post_story(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "post_story";
    let app = ctx.state();
    let file_path: String = args.get("file_path")?;
    let period_hours: i64 = args.get("period")?;
    let opts = PostOpts {
        pinned: args.get("pinned")?,
        protect_content: args.get("protect_content")?,
        period: match period_seconds(period_hours) {
            Ok(p) => p,
            Err(text) => return Ok(text),
        },
    };
    let caption = match caption_args(&args) {
        Ok(c) => c,
        Err(text) => return Ok(text),
    };
    let privacy = match privacy_args(&args) {
        Ok(p) => p.unwrap_or(PrivacyArgs {
            audience: Audience::Everyone,
            allow: Vec::new(),
            disallow: Vec::new(),
        }),
        Err(text) => return Ok(text),
    };
    let (ctx, args, file_path, caption, privacy) = (&ctx, &args, &file_path, &caption, &privacy);
    Box::pin(with_account(
        app,
        account_arg(args),
        false,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let path = match story_file(ctx, file_path, TOOL).await {
                Ok(p) => p,
                Err(text) => return Ok(text),
            };
            let owner = match resolve_owner(&acc, target.as_ref()).await {
                Ok(o) => o,
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            let rules = match resolve_privacy(app, &acc, TOOL, &owner, privacy).await {
                Ok(r) => r,
                Err(text) => return Ok(text),
            };
            let run = async {
                let caption = rendered_caption(&acc, caption.as_ref()).await?;
                let media = upload_story_media(&acc.client, &path).await?;
                let random_id = random_long();
                let req =
                    send_story_request(owner.input.clone(), media, caption, rules, opts, random_id);
                let updates = acc.client.invoke(&req).await?;
                acc.client.feed_own_updates(&updates);
                Ok::<_, ResolveError>(posted_story_id(&updates, random_id))
            };
            Ok(match run.await {
                Ok(id) => {
                    let hours = opts.period.map_or(24, |s| s / 3600);
                    let what = id.map_or_else(|| "Story".to_owned(), |id| format!("Story {id}"));
                    let mut text = format!(
                        "{what} posted to {} from {} (visible to {}, active for {hours} hours",
                        owner.label,
                        path.display(),
                        privacy.audience.name()
                    );
                    if opts.pinned {
                        text.push_str(", kept on the profile");
                    }
                    text.push_str(").");
                    if let Some(id) = id {
                        let _ = write!(text, "\nStoryID: {id}");
                    }
                    text
                }
                Err(e) => error_reply(TOOL, &e),
            })
        },
    ))
    .await
}

async fn edit_story(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "edit_story";
    let app = ctx.state();
    let raw_id: i64 = args.get("story_id")?;
    let id = match story_id(raw_id, "story_id") {
        Ok(id) => id,
        Err(text) => return Ok(text),
    };
    let file_path: Option<String> = args.get("file_path")?;
    let file_path = file_path.filter(|p| !p.is_empty());
    let caption = match caption_args(&args) {
        Ok(c) => c,
        Err(text) => return Ok(text),
    };
    let privacy = match privacy_args(&args) {
        Ok(p) => p,
        Err(text) => return Ok(text),
    };
    if file_path.is_none() && caption.is_none() && privacy.is_none() {
        return Ok("Error: Pass file_path, caption and/or privacy: nothing to change.".into());
    }
    let (ctx, args, file_path, caption, privacy) = (&ctx, &args, &file_path, &caption, &privacy);
    Box::pin(with_account(
        app,
        account_arg(args),
        false,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let path = match file_path {
                Some(raw) => match story_file(ctx, raw, TOOL).await {
                    Ok(p) => Some(p),
                    Err(text) => return Ok(text),
                },
                None => None,
            };
            let owner = match resolve_owner(&acc, target.as_ref()).await {
                Ok(o) => o,
                Err(e) => return Ok(error_reply(TOOL, &e)),
            };
            let rules = match privacy {
                Some(p) => match resolve_privacy(app, &acc, TOOL, &owner, p).await {
                    Ok(r) => Some(r),
                    Err(text) => return Ok(text),
                },
                None => None,
            };
            let mut changed = Vec::new();
            if path.is_some() {
                changed.push("media");
            }
            if caption.is_some() {
                changed.push("caption");
            }
            if rules.is_some() {
                changed.push("privacy");
            }
            let run = async {
                let caption = rendered_caption(&acc, caption.as_ref()).await?;
                let media = match &path {
                    Some(p) => Some(upload_story_media(&acc.client, p).await?),
                    None => None,
                };
                let req = edit_story_request(owner.input.clone(), id, media, caption, rules);
                let updates = acc.client.invoke(&req).await?;
                acc.client.feed_own_updates(&updates);
                Ok::<_, ResolveError>(())
            };
            Ok(match run.await {
                Ok(()) => format!(
                    "Story {id} of {} updated: {}.",
                    owner.label,
                    changed.join(", ")
                ),
                Err(e) => error_reply(TOOL, &e),
            })
        },
    ))
    .await
}

// ---------------------------------------------------------------------------------------------
// delete_stories / pin_stories
// ---------------------------------------------------------------------------------------------

/// `Done: [..]` plus the ids Telegram did not report, for a change on several stories.
fn change_reply(summary: &str, asked: &[i32], done: &[i32], not_done: &str) -> String {
    let rest: Vec<i32> = asked
        .iter()
        .copied()
        .filter(|i| !done.contains(i))
        .collect();
    let mut text = format!("{summary}: {}.", jsonfmt::dumps(&done).unwrap_or_default());
    if !rest.is_empty() {
        let _ = write!(
            text,
            "\n{not_done}: {}.",
            jsonfmt::dumps(&rest).unwrap_or_default()
        );
    }
    text
}

async fn delete_stories(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "delete_stories";
    let app = ctx.state();
    let raw: Vec<i64> = args.get("story_ids")?;
    let ids = match story_id_list(&raw, "story_ids") {
        Ok(ids) => ids,
        Err(text) => return Ok(text),
    };
    let (args, ids) = (&args, &ids);
    Box::pin(with_account(
        app,
        account_arg(args),
        false,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                let req = functions::stories::DeleteStories {
                    peer: owner.input.clone(),
                    id: ids.clone(),
                };
                let done = acc.client.invoke(&req).await?;
                Ok::<_, ResolveError>(change_reply(
                    &format!("Deleted stories of {}", owner.label),
                    ids,
                    &done,
                    "Not deleted (not found or not yours)",
                ))
            };
            Ok(run.await.unwrap_or_else(|e| error_reply(TOOL, &e)))
        },
    ))
    .await
}

async fn pin_stories(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "pin_stories";
    let app = ctx.state();
    let raw: Vec<i64> = args.get("story_ids")?;
    let ids = match story_id_list(&raw, "story_ids") {
        Ok(ids) => ids,
        Err(text) => return Ok(text),
    };
    let pinned: bool = args.get("pinned")?;
    let (args, ids) = (&args, &ids);
    Box::pin(with_account(
        app,
        account_arg(args),
        false,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                let req = functions::stories::TogglePinned {
                    peer: owner.input.clone(),
                    id: ids.clone(),
                    pinned,
                };
                let done = acc.client.invoke(&req).await?;
                let place = if owner.is_me() {
                    owner.label.clone()
                } else {
                    format!("the profile of {}", owner.label)
                };
                let summary = if pinned {
                    format!("Kept on {place}")
                } else {
                    format!("Removed from {place}")
                };
                Ok::<_, ResolveError>(change_reply(
                    &summary,
                    ids,
                    &done,
                    "Unchanged (already so, not found or not yours)",
                ))
            };
            Ok(run.await.unwrap_or_else(|e| error_reply(TOOL, &e)))
        },
    ))
    .await
}

// ---------------------------------------------------------------------------------------------
// get_story_viewers
// ---------------------------------------------------------------------------------------------

/// The arguments of `get_story_viewers` after checking.
#[derive(Debug)]
struct ViewerArgs {
    id: i32,
    reactions: bool,
    just_contacts: bool,
    reactions_first: bool,
    query: Option<String>,
    offset: Option<String>,
    limit: i32,
}

fn viewer_args(args: &Args) -> Result<ViewerArgs, String> {
    let raw = args.raw("story_id").and_then(Value::as_i64).unwrap_or(0);
    let flag = |name: &str| args.raw(name).and_then(Value::as_bool).unwrap_or(false);
    let text = |name: &str| {
        args.raw(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let out = ViewerArgs {
        id: story_id(raw, "story_id")?,
        reactions: flag("reactions"),
        just_contacts: flag("just_contacts"),
        reactions_first: flag("reactions_first"),
        query: text("query"),
        offset: text("offset"),
        limit: page_limit(args.raw("limit").and_then(Value::as_i64).unwrap_or(50))?,
    };
    if out.reactions && (out.just_contacts || out.reactions_first || out.query.is_some()) {
        return Err(
            "Error: just_contacts, reactions_first and query apply to the viewer list \
             (reactions=false)."
                .into(),
        );
    }
    Ok(out)
}

fn views_list_request(
    peer: enums::InputPeer,
    v: &ViewerArgs,
) -> functions::stories::GetStoryViewsList {
    functions::stories::GetStoryViewsList {
        just_contacts: v.just_contacts,
        reactions_first: v.reactions_first,
        forwards_first: false,
        peer,
        q: v.query.clone(),
        id: v.id,
        offset: v.offset.clone().unwrap_or_default(),
        limit: v.limit,
    }
}

fn reactions_list_request(
    peer: enums::InputPeer,
    v: &ViewerArgs,
) -> functions::stories::GetStoryReactionsList {
    functions::stories::GetStoryReactionsList {
        forwards_first: false,
        peer,
        id: v.id,
        reaction: None,
        offset: v.offset.clone(),
        limit: v.limit,
    }
}

/// A message that shared a story publicly: its chat and id.
fn forward_record(message: &enums::Message, peers: &Peers<'_>) -> Option<(enums::Peer, Value)> {
    let enums::Message::Message(m) = message else {
        return None;
    };
    let record = json!({
        "type": "forward",
        "peer": peers.record(&m.peer_id),
        "message_id": m.id,
        "date": iso(m.date),
    });
    Some((m.peer_id.clone(), record))
}

/// The viewer list as JSON; peers on the blocklist are left out and counted.
fn viewers_record(app: &App, id: i32, list: &types::stories::StoryViewsList) -> Value {
    let peers = Peers {
        users: &list.users,
        chats: &list.chats,
    };
    let mut items = Vec::with_capacity(list.views.len());
    let mut skipped = 0u32;
    for view in &list.views {
        let (peer, record) = match view {
            enums::StoryView::StoryView(v) => {
                let peer = enums::Peer::User(Box::new(types::PeerUser { user_id: v.user_id }));
                let mut r = Map::new();
                r.insert("type".into(), json!("view"));
                r.insert("user".into(), peers.record(&peer));
                r.insert("date".into(), iso(v.date));
                if let Some(reaction) = &v.reaction {
                    r.insert("reaction".into(), reaction_text(reaction));
                }
                if v.blocked || v.blocked_my_stories_from {
                    r.insert("blocked".into(), json!(v.blocked));
                    r.insert(
                        "hidden_from_my_stories".into(),
                        json!(v.blocked_my_stories_from),
                    );
                }
                (peer, Value::Object(r))
            }
            enums::StoryView::PublicForward(f) => match forward_record(&f.message, &peers) {
                Some(x) => x,
                None => continue,
            },
            enums::StoryView::PublicRepost(r) => {
                let record = json!({
                    "type": "repost",
                    "peer": peers.record(&r.peer_id),
                    "story_id": story_item_id(&r.story),
                });
                (r.peer_id.clone(), record)
            }
            _ => continue,
        };
        if peers.blocked(app, &peer) {
            skipped += 1;
            continue;
        }
        items.push(record);
    }
    json!({
        "story_id": id,
        "views_count": list.views_count,
        "forwards_count": list.forwards_count,
        "reactions_count": list.reactions_count,
        "count": list.count,
        "viewers": items,
        "next_offset": list.next_offset,
        "privacy_skipped": skipped,
    })
}

/// The reaction list as JSON; peers on the blocklist are left out and counted.
fn reactions_record(app: &App, id: i32, list: &types::stories::StoryReactionsList) -> Value {
    let peers = Peers {
        users: &list.users,
        chats: &list.chats,
    };
    let mut items = Vec::with_capacity(list.reactions.len());
    let mut skipped = 0u32;
    for reaction in &list.reactions {
        let (peer, record) = match reaction {
            enums::StoryReaction::StoryReaction(r) => {
                let record = json!({
                    "type": "reaction",
                    "peer": peers.record(&r.peer_id),
                    "reaction": reaction_text(&r.reaction),
                    "date": iso(r.date),
                });
                (r.peer_id.clone(), record)
            }
            enums::StoryReaction::PublicForward(f) => match forward_record(&f.message, &peers) {
                Some(x) => x,
                None => continue,
            },
            enums::StoryReaction::PublicRepost(r) => {
                let record = json!({
                    "type": "repost",
                    "peer": peers.record(&r.peer_id),
                    "story_id": story_item_id(&r.story),
                });
                (r.peer_id.clone(), record)
            }
            _ => continue,
        };
        if peers.blocked(app, &peer) {
            skipped += 1;
            continue;
        }
        items.push(record);
    }
    json!({
        "story_id": id,
        "count": list.count,
        "reactions": items,
        "next_offset": list.next_offset,
        "privacy_skipped": skipped,
    })
}

async fn get_story_viewers(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_story_viewers";
    let app = ctx.state();
    let viewers = match viewer_args(&args) {
        Ok(v) => v,
        Err(text) => return Ok(text),
    };
    let (args, viewers) = (&args, &viewers);
    Box::pin(with_account(
        app,
        account_arg(args),
        true,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Read).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                let value = if viewers.reactions {
                    let req = reactions_list_request(owner.input.clone(), viewers);
                    let enums::stories::StoryReactionsList::StoryReactionsList(list) =
                        acc.client.invoke(&req).await?
                    else {
                        return Err(unexpected());
                    };
                    reactions_record(app, viewers.id, &list)
                } else {
                    let req = views_list_request(owner.input.clone(), viewers);
                    let enums::stories::StoryViewsList::StoryViewsList(list) =
                        acc.client.invoke(&req).await?
                    else {
                        return Err(unexpected());
                    };
                    viewers_record(app, viewers.id, &list)
                };
                Ok::<_, ResolveError>(value)
            };
            Ok(match run.await {
                Ok(value) => jsonfmt::dumps_indent2(&value).unwrap_or_default(),
                Err(e) => error_reply(TOOL, &e),
            })
        },
    ))
    .await
}

// ---------------------------------------------------------------------------------------------
// react_to_story / mark_stories_read
// ---------------------------------------------------------------------------------------------

async fn react_to_story(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "react_to_story";
    let app = ctx.state();
    let raw_id: i64 = args.get("story_id")?;
    let id = match story_id(raw_id, "story_id") {
        Ok(id) => id,
        Err(text) => return Ok(text),
    };
    let emoji: String = args.get("emoji")?;
    let reaction = match parse_reaction(&emoji) {
        Ok(r) => r,
        Err(text) => return Ok(text),
    };
    let (args, emoji, reaction) = (&args, &emoji, &reaction);
    Box::pin(with_account(
        app,
        account_arg(args),
        false,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                let req = functions::stories::SendReaction {
                    add_to_recent: false,
                    peer: owner.input.clone(),
                    story_id: id,
                    reaction: reaction.clone(),
                };
                let updates = acc.client.invoke(&req).await?;
                acc.client.feed_own_updates(&updates);
                Ok::<_, ResolveError>(if emoji.is_empty() {
                    format!("Reaction removed from story {id} of {}.", owner.label)
                } else {
                    format!("Reaction '{emoji}' sent to story {id} of {}.", owner.label)
                })
            };
            Ok(run.await.unwrap_or_else(|e| error_reply(TOOL, &e)))
        },
    ))
    .await
}

async fn mark_stories_read(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "mark_stories_read";
    let app = ctx.state();
    let raw_id: i64 = args.get("max_id")?;
    let max_id = match story_id(raw_id, "max_id") {
        Ok(id) => id,
        Err(text) => return Ok(text),
    };
    let args = &args;
    Box::pin(with_account(
        app,
        account_arg(args),
        false,
        |acc| async move {
            let target = match check_peer(app, &acc, TOOL, args, PolicyAction::Write).await {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let run = async {
                let owner = resolve_owner(&acc, target.as_ref()).await?;
                let marked = owner
                    .entity
                    .as_ref()
                    .and_then(Entity::marked_id)
                    .unwrap_or(0);
                if let Some(err) = app.policy.read_status_error(marked) {
                    return Ok(tg_core::errors::privacy_refusal(TOOL, Some(err)));
                }
                let req = functions::stories::ReadStories {
                    peer: owner.input.clone(),
                    max_id,
                };
                let newly = acc.client.invoke(&req).await?;
                Ok::<_, ResolveError>(format!(
                    "Stories of {} up to {max_id} marked as seen. Newly marked: {}.",
                    owner.label,
                    jsonfmt::dumps(&newly).unwrap_or_default()
                ))
            };
            Ok(run.await.unwrap_or_else(|e| error_reply(TOOL, &e)))
        },
    ))
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tg_mcp::ToolOutput;
    use tl_api::runtime::{Deserializable as _, write_tl_bytes};

    use super::*;
    use crate::runtime::Accounts;

    /// A `user` object with a first name and an optional username.
    fn user(id: i64, first_name: &str, username: Option<&str>) -> enums::User {
        let mut flags = 1u32 << 1;
        if username.is_some() {
            flags |= 1 << 3;
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&0xb1b8_cc83_u32.to_le_bytes());
        buf.extend_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&id.to_le_bytes());
        write_tl_bytes(&mut buf, first_name.as_bytes());
        if let Some(u) = username {
            write_tl_bytes(&mut buf, u.as_bytes());
        }
        enums::User::from_bytes(&buf).unwrap()
    }

    fn peer_user(user_id: i64) -> enums::Peer {
        enums::Peer::User(Box::new(types::PeerUser { user_id }))
    }

    fn photo_media() -> enums::MessageMedia {
        enums::MessageMedia::Photo(Box::new(types::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            photo: Some(enums::Photo::Photo(Box::new(types::Photo {
                has_stickers: false,
                id: 1,
                access_hash: 2,
                file_reference: Vec::new(),
                date: 0,
                sizes: vec![enums::PhotoSize::PhotoSize(Box::new(types::PhotoSize {
                    r#type: "y".into(),
                    w: 720,
                    h: 1280,
                    size: 1000,
                }))],
                video_sizes: None,
                dc_id: 2,
            }))),
            ttl_seconds: None,
            video: None,
        }))
    }

    fn video_media(duration: f64) -> enums::MessageMedia {
        enums::MessageMedia::Document(Box::new(types::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: true,
            round: false,
            voice: false,
            live_photo: false,
            document: Some(enums::Document::Document(Box::new(types::Document {
                id: 3,
                access_hash: 4,
                file_reference: Vec::new(),
                date: 0,
                mime_type: "video/mp4".into(),
                size: 5000,
                thumbs: None,
                video_thumbs: None,
                dc_id: 2,
                attributes: vec![enums::DocumentAttribute::Video(Box::new(
                    types::DocumentAttributeVideo {
                        round_message: false,
                        supports_streaming: true,
                        nosound: false,
                        duration,
                        w: 1080,
                        h: 1920,
                        preload_prefix_size: None,
                        video_start_ts: None,
                        video_codec: None,
                    },
                ))],
            }))),
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }))
    }

    fn story(id: i32, media: enums::MessageMedia) -> types::StoryItem {
        types::StoryItem {
            pinned: false,
            public: true,
            close_friends: false,
            min: false,
            noforwards: false,
            edited: false,
            contacts: false,
            selected_contacts: false,
            out: false,
            id,
            date: 1_700_000_000,
            from_id: None,
            fwd_from: None,
            expire_date: 1_700_086_400,
            caption: Some("hello".into()),
            entities: None,
            media,
            media_areas: None,
            privacy: None,
            views: None,
            sent_reaction: None,
            albums: None,
            music: None,
        }
    }

    fn item(s: types::StoryItem) -> enums::StoryItem {
        enums::StoryItem::StoryItem(Box::new(s))
    }

    fn args(v: Value) -> Args {
        match v {
            Value::Object(map) => Args::from_validated(map),
            _ => Args::default(),
        }
    }

    /// An app with no account and the given chat lists.
    fn app(dir: &tempfile::TempDir, allowed: Option<&str>, blocked: &str) -> App {
        let aliases = dir.path().join("aliases.json");
        App::from_env(Accounts::default(), |k| match k {
            "TELEGRAM_ALLOWED_CHAT_IDS" => allowed.map(str::to_owned),
            "TELEGRAM_BLOCKED_CHAT_IDS" => Some(blocked.to_owned()),
            "TELEGRAM_ALIASES_FILE" => Some(aliases.display().to_string()),
            "HOME" => Some(dir.path().display().to_string()),
            _ => None,
        })
    }

    #[test]
    fn story_ids_are_checked() {
        assert_eq!(story_id(5, "story_id"), Ok(5));
        assert!(story_id(0, "story_id").unwrap_err().starts_with("Error: "));
        assert!(story_id(-1, "story_id").is_err());
        assert!(story_id(i64::from(i32::MAX) + 1, "story_id").is_err());
        assert_eq!(story_id_list(&[3, 1, 3], "story_ids"), Ok(vec![3, 1]));
        assert!(
            story_id_list(&[], "story_ids")
                .unwrap_err()
                .contains("at least one")
        );
        assert!(story_id_list(&[1, 0], "story_ids").is_err());
        assert_eq!(page_limit(1), Ok(1));
        assert_eq!(page_limit(100), Ok(100));
        assert!(page_limit(0).is_err());
        assert!(page_limit(101).is_err());
    }

    #[test]
    fn periods_map_to_seconds() {
        assert_eq!(period_seconds(24), Ok(None));
        assert_eq!(period_seconds(6), Ok(Some(21_600)));
        assert_eq!(period_seconds(12), Ok(Some(43_200)));
        assert_eq!(period_seconds(48), Ok(Some(172_800)));
        assert!(period_seconds(36).unwrap_err().contains("6, 12, 24 or 48"));
        assert!(period_seconds(0).is_err());
    }

    #[test]
    fn reactions_are_parsed() {
        assert_eq!(parse_reaction(""), Ok(enums::Reaction::Empty));
        assert!(matches!(
            parse_reaction("👍"),
            Ok(enums::Reaction::Emoji(e)) if e.emoticon == "👍"
        ));
        assert!(matches!(
            parse_reaction("custom:42"),
            Ok(enums::Reaction::CustomEmoji(c)) if c.document_id == 42
        ));
        assert!(parse_reaction("custom:x").is_err());
        assert!(parse_reaction("custom:0").is_err());
        assert_eq!(reaction_text(&enums::Reaction::Paid), json!("paid"));
        assert_eq!(reaction_text(&enums::Reaction::Empty), Value::Null);
    }

    #[test]
    fn audiences_take_the_right_user_lists() {
        assert_eq!(
            Audience::parse("close_friends"),
            Some(Audience::CloseFriends)
        );
        assert_eq!(Audience::parse("nobody"), None);
        assert!(check_audience(Audience::Everyone, 0, 2).is_ok());
        assert!(check_audience(Audience::Contacts, 0, 1).is_ok());
        assert!(check_audience(Audience::Selected, 2, 0).is_ok());
        assert!(check_audience(Audience::CloseFriends, 0, 0).is_ok());
        assert!(check_audience(Audience::Selected, 0, 0).is_err());
        assert!(check_audience(Audience::Selected, 1, 1).is_err());
        assert!(check_audience(Audience::Everyone, 1, 0).is_err());
        assert!(check_audience(Audience::CloseFriends, 0, 1).is_err());
    }

    #[test]
    fn privacy_rules_follow_the_audience() {
        use enums::InputPrivacyRule as R;
        let u = |id| {
            enums::InputUser::InputUser(Box::new(types::InputUser {
                user_id: id,
                access_hash: 0,
            }))
        };
        assert_eq!(
            privacy_rules(Audience::Everyone, Vec::new(), Vec::new()),
            vec![R::InputPrivacyValueAllowAll]
        );
        let rules = privacy_rules(Audience::Contacts, Vec::new(), vec![u(7)]);
        assert!(matches!(
            rules.as_slice(),
            [R::InputPrivacyValueAllowContacts, R::InputPrivacyValueDisallowUsers(d)]
                if d.users == vec![u(7)]
        ));
        assert_eq!(
            privacy_rules(Audience::CloseFriends, Vec::new(), Vec::new()),
            vec![R::InputPrivacyValueAllowCloseFriends]
        );
        let rules = privacy_rules(Audience::Selected, vec![u(1), u(2)], Vec::new());
        assert!(matches!(
            rules.as_slice(),
            [R::InputPrivacyValueAllowUsers(a)] if a.users == vec![u(1), u(2)]
        ));
    }

    #[test]
    fn privacy_arguments_are_read() {
        let p = privacy_args(&args(
            json!({"privacy": "selected", "allow_users": [1, "@a"]}),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(p.audience, Audience::Selected);
        assert_eq!(p.allow.len(), 2);
        assert!(
            privacy_args(&args(json!({"privacy": null})))
                .unwrap()
                .is_none()
        );
        assert!(
            privacy_args(&args(json!({"privacy": null, "allow_users": [1]})))
                .unwrap_err()
                .contains("need privacy")
        );
        assert!(privacy_args(&args(json!({"privacy": "nobody"}))).is_err());
        assert!(privacy_args(&args(json!({"privacy": "selected"}))).is_err());
    }

    #[test]
    fn caption_arguments_follow_send_file() {
        let (text, format) = caption_args(&args(json!({"caption": "*hi*", "parse_mode": "html"})))
            .unwrap()
            .unwrap();
        assert_eq!(text, "*hi*");
        assert!(matches!(format, CaptionFormat::Mode(Some(m)) if m == "html"));
        assert!(
            caption_args(&args(json!({"caption": null})))
                .unwrap()
                .is_none()
        );
        assert!(
            caption_args(&args(json!({"caption": "x", "parse_mode": "rich"})))
                .unwrap_err()
                .contains("not supported")
        );
    }

    #[test]
    fn list_arguments_keep_feed_options_to_the_feed() {
        let l = list_args(&args(json!({"source": "active", "peer": null}))).unwrap();
        assert_eq!(l.source, Source::Active);
        assert_eq!((l.offset_id, l.limit), (0, 20));
        let l = list_args(&args(
            json!({"source": "active", "hidden": true, "state": "s1"}),
        ))
        .unwrap();
        assert!(l.hidden);
        assert_eq!(l.state.as_deref(), Some("s1"));
        let err = list_args(&args(json!({"source": "pinned", "hidden": true}))).unwrap_err();
        assert!(err.contains("feed only"), "{err}");
        assert!(list_args(&args(json!({"source": "active", "peer": 5, "state": "s"}))).is_err());
        let l = list_args(&args(
            json!({"source": "archive", "offset_id": 9, "limit": 5}),
        ))
        .unwrap();
        assert_eq!((l.source, l.offset_id, l.limit), (Source::Archive, 9, 5));
        assert!(list_args(&args(json!({"source": "saved"}))).is_err());
        assert!(list_args(&args(json!({"source": "pinned", "limit": 500}))).is_err());
        assert!(list_args(&args(json!({"source": "pinned", "offset_id": -1}))).is_err());
    }

    #[test]
    fn the_feed_request_pages_with_the_state() {
        let first = all_stories_request(false, None);
        assert!(!first.next && !first.hidden && first.state.is_none());
        let next = all_stories_request(true, Some("abc".into()));
        assert!(next.next && next.hidden);
        assert_eq!(next.state.as_deref(), Some("abc"));
    }

    #[test]
    fn a_story_record_has_every_field() {
        let users = vec![user(10, "Ann", Some("ann"))];
        let peers = Peers {
            users: &users,
            chats: &[],
        };
        let mut s = story(5, video_media(14.5));
        s.from_id = Some(peer_user(10));
        s.views = Some(enums::StoryViews::StoryViews(Box::new(types::StoryViews {
            has_viewers: true,
            views_count: 12,
            forwards_count: Some(1),
            reactions: Some(vec![enums::ReactionCount::ReactionCount(Box::new(
                types::ReactionCount {
                    chosen_order: None,
                    reaction: enums::Reaction::Emoji(Box::new(types::ReactionEmoji {
                        emoticon: "🔥".into(),
                    })),
                    count: 3,
                },
            ))]),
            reactions_count: Some(3),
            recent_viewers: None,
        })));
        s.sent_reaction = Some(enums::Reaction::CustomEmoji(Box::new(
            types::ReactionCustomEmoji { document_id: 9 },
        )));
        let r = story_record(&item(s.clone()), &peers, Some(5));
        assert_eq!(r["id"], json!(5));
        assert_eq!(r["date"], json!("2023-11-14T22:13:20+00:00"));
        assert_eq!(r["author"]["name"], json!("Ann"));
        assert_eq!(r["author"]["username"], json!("ann"));
        assert_eq!(r["caption"], json!("hello"));
        assert_eq!(r["media"]["type"], json!("video"));
        assert_eq!(r["media"]["duration"], json!(14.5));
        assert_eq!(r["privacy"]["audience"], json!("everyone"));
        assert_eq!(r["views"]["views"], json!(12));
        assert_eq!(r["views"]["reaction_counts"][0]["reaction"], json!("🔥"));
        assert_eq!(r["your_reaction"], json!("custom:9"));
        assert_eq!(r["seen"], json!(true));
        assert_eq!(
            story_record(&item(s.clone()), &peers, Some(4))["seen"],
            json!(false)
        );
        assert_eq!(
            story_record(&item(s.clone()), &peers, None)["seen"],
            Value::Null
        );
        // Own stories: seen does not apply; the rules name the exceptions.
        s.out = true;
        s.public = false;
        s.contacts = true;
        s.privacy = Some(vec![
            enums::PrivacyRule::PrivacyValueAllowContacts,
            enums::PrivacyRule::PrivacyValueDisallowUsers(Box::new(
                types::PrivacyValueDisallowUsers { users: vec![77] },
            )),
        ]);
        let r = story_record(&item(s), &peers, Some(9));
        assert_eq!(r["seen"], Value::Null);
        assert_eq!(r["own"], json!(true));
        assert_eq!(r["privacy"]["audience"], json!("contacts"));
        assert_eq!(r["privacy"]["disallow_users"], json!([77]));
        // A photo story, an unknown author, skipped and deleted items.
        let mut p = story(6, photo_media());
        p.caption = None;
        p.from_id = Some(peer_user(99));
        let r = story_record(&item(p), &peers, None);
        assert_eq!(
            r["media"],
            json!({"type": "photo", "width": 720, "height": 1280})
        );
        assert_eq!(r["caption"], Value::Null);
        assert_eq!(r["author"], json!({"id": 99}));
        let skipped = enums::StoryItem::Skipped(Box::new(types::StoryItemSkipped {
            close_friends: true,
            live: false,
            id: 7,
            date: 1,
            expire_date: 2,
        }));
        let r = story_record(&skipped, &peers, Some(7));
        assert_eq!(
            (r["skipped"].clone(), r["seen"].clone()),
            (json!(true), json!(true))
        );
        let deleted = enums::StoryItem::Deleted(Box::new(types::StoryItemDeleted { id: 8 }));
        assert_eq!(
            story_record(&deleted, &peers, None),
            json!({"id": 8, "deleted": true})
        );
    }

    #[test]
    fn the_feed_leaves_out_blocked_peers() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(&dir, None, "@spam");
        let users = vec![user(10, "Ann", Some("ann")), user(11, "Spam", Some("spam"))];
        let peer_stories = |id| {
            enums::PeerStories::PeerStories(Box::new(types::PeerStories {
                peer: peer_user(id),
                max_read_id: Some(5),
                stories: vec![item(story(5, photo_media())), item(story(6, photo_media()))],
            }))
        };
        let answer = enums::stories::AllStories::AllStories(Box::new(types::stories::AllStories {
            has_more: true,
            count: 2,
            state: "st".into(),
            peer_stories: vec![peer_stories(10), peer_stories(11)],
            chats: Vec::new(),
            users,
            stealth_mode: enums::StoriesStealthMode::StoriesStealthMode(Box::new(
                types::StoriesStealthMode {
                    active_until_date: None,
                    cooldown_until_date: None,
                },
            )),
        }));
        let r = feed_record(&app, &answer, false);
        assert_eq!(r["has_more"], json!(true));
        assert_eq!(r["state"], json!("st"));
        assert_eq!(r["privacy_skipped"], json!(1));
        let peers = r["peers"].as_array().unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0]["peer"]["id"], json!(10));
        assert_eq!(peers[0]["stories"][0]["seen"], json!(true));
        assert_eq!(peers[0]["stories"][1]["seen"], json!(false));
        // An allowlist hides everyone not on it.
        let only = self::app(&dir, Some("10"), "");
        let r = feed_record(&only, &answer, false);
        assert_eq!(r["privacy_skipped"], json!(1));
        let unchanged = enums::stories::AllStories::NotModified(Box::new(
            types::stories::AllStoriesNotModified {
                state: "st2".into(),
                stealth_mode: enums::StoriesStealthMode::StoriesStealthMode(Box::new(
                    types::StoriesStealthMode {
                        active_until_date: None,
                        cooldown_until_date: None,
                    },
                )),
            },
        ));
        let r = feed_record(&app, &unchanged, true);
        assert_eq!(r["modified"], json!(false));
        assert_eq!(r["state"], json!("st2"));
    }

    #[test]
    fn story_lists_report_the_next_page() {
        let answer = types::stories::Stories {
            count: 10,
            stories: vec![item(story(9, photo_media())), item(story(4, photo_media()))],
            pinned_to_top: Some(vec![9]),
            chats: Vec::new(),
            users: Vec::new(),
        };
        let me = Owner::me();
        let r = stories_record("pinned", &me, &answer, None, Some(2));
        assert_eq!(r["peer"], json!("me"));
        assert_eq!(r["count"], json!(10));
        assert_eq!(r["next_offset_id"], json!(4));
        assert_eq!(r["pinned_to_top"], json!([9]));
        let r = stories_record("pinned", &me, &answer, None, Some(5));
        assert_eq!(r["next_offset_id"], Value::Null);
        let r = stories_record("by_id", &me, &answer, None, None);
        assert!(r.get("next_offset_id").is_none());
    }

    #[test]
    fn the_posted_story_id_comes_from_the_updates() {
        let updates = |list| {
            enums::Updates::Updates(Box::new(types::Updates {
                updates: list,
                users: Vec::new(),
                chats: Vec::new(),
                date: 0,
                seq: 0,
            }))
        };
        let id_update = |id, random_id| {
            enums::Update::StoryID(Box::new(types::UpdateStoryID { id, random_id }))
        };
        let story_update = enums::Update::Story(Box::new(types::UpdateStory {
            peer: peer_user(1),
            story: item(story(31, photo_media())),
        }));
        assert_eq!(
            posted_story_id(&updates(vec![id_update(30, 7), id_update(29, 8)]), 8),
            Some(29)
        );
        assert_eq!(posted_story_id(&updates(vec![story_update]), 8), Some(31));
        assert_eq!(posted_story_id(&updates(Vec::new()), 8), None);
        assert_eq!(posted_story_id(&enums::Updates::TooLong, 8), None);
    }

    #[test]
    fn send_and_edit_requests_carry_the_options() {
        let media = enums::InputMedia::Empty;
        let opts = PostOpts {
            pinned: true,
            protect_content: true,
            period: Some(21_600),
        };
        let req = send_story_request(
            enums::InputPeer::InputPeerSelf,
            media.clone(),
            Some(("cap".into(), Vec::new())),
            vec![enums::InputPrivacyRule::InputPrivacyValueAllowCloseFriends],
            opts,
            77,
        );
        assert!(req.pinned && req.noforwards && !req.fwd_modified);
        assert_eq!(req.caption.as_deref(), Some("cap"));
        assert_eq!(req.entities, Some(Vec::new()));
        assert_eq!(req.period, Some(21_600));
        assert_eq!(req.random_id, 77);
        assert_eq!(
            req.privacy_rules,
            vec![enums::InputPrivacyRule::InputPrivacyValueAllowCloseFriends]
        );
        let req = send_story_request(
            enums::InputPeer::InputPeerSelf,
            media,
            None,
            Vec::new(),
            PostOpts::default(),
            1,
        );
        assert!(req.caption.is_none() && req.entities.is_none() && req.period.is_none());
        assert!(!req.pinned && !req.noforwards);
        // Only what is given changes; an empty caption clears it.
        let req = edit_story_request(
            enums::InputPeer::InputPeerSelf,
            4,
            None,
            Some((String::new(), Vec::new())),
            None,
        );
        assert_eq!(req.id, 4);
        assert_eq!(req.caption.as_deref(), Some(""));
        assert!(req.media.is_none() && req.privacy_rules.is_none());
        let req = edit_story_request(enums::InputPeer::InputPeerSelf, 4, None, None, Some(vec![]));
        assert!(req.caption.is_none() && req.entities.is_none());
        assert_eq!(req.privacy_rules, Some(Vec::new()));
    }

    #[test]
    fn viewer_arguments_and_requests() {
        let v = viewer_args(&args(json!({"story_id": 3, "query": "an", "limit": 10}))).unwrap();
        let req = views_list_request(enums::InputPeer::InputPeerSelf, &v);
        assert_eq!((req.id, req.limit), (3, 10));
        assert_eq!(req.q.as_deref(), Some("an"));
        assert_eq!(req.offset, "");
        let v = viewer_args(&args(
            json!({"story_id": 3, "reactions": true, "offset": "o1"}),
        ))
        .unwrap();
        let req = reactions_list_request(enums::InputPeer::InputPeerSelf, &v);
        assert_eq!(req.offset.as_deref(), Some("o1"));
        assert_eq!(req.limit, 50);
        assert!(req.reaction.is_none());
        let err = viewer_args(&args(
            json!({"story_id": 3, "reactions": true, "query": "x"}),
        ))
        .unwrap_err();
        assert!(err.contains("viewer list"), "{err}");
        assert!(viewer_args(&args(json!({"story_id": 0}))).is_err());
    }

    #[test]
    fn viewer_lists_name_people_and_skip_blocked_ones() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(&dir, None, "11");
        let list = types::stories::StoryViewsList {
            count: 2,
            views_count: 2,
            forwards_count: 0,
            reactions_count: 1,
            views: vec![
                enums::StoryView::StoryView(Box::new(types::StoryView {
                    blocked: false,
                    blocked_my_stories_from: false,
                    user_id: 10,
                    date: 1_700_000_000,
                    reaction: Some(enums::Reaction::Emoji(Box::new(types::ReactionEmoji {
                        emoticon: "❤".into(),
                    }))),
                })),
                enums::StoryView::StoryView(Box::new(types::StoryView {
                    blocked: false,
                    blocked_my_stories_from: false,
                    user_id: 11,
                    date: 1_700_000_000,
                    reaction: None,
                })),
            ],
            chats: Vec::new(),
            users: vec![user(10, "Ann", None), user(11, "Bob", None)],
            next_offset: Some("n".into()),
        };
        let r = viewers_record(&app, 3, &list);
        assert_eq!(r["privacy_skipped"], json!(1));
        assert_eq!(r["next_offset"], json!("n"));
        let viewers = r["viewers"].as_array().unwrap();
        assert_eq!(viewers.len(), 1);
        assert_eq!(viewers[0]["user"]["name"], json!("Ann"));
        assert_eq!(viewers[0]["reaction"], json!("❤"));
        let reactions = types::stories::StoryReactionsList {
            count: 1,
            reactions: vec![enums::StoryReaction::StoryReaction(Box::new(
                types::StoryReaction {
                    peer_id: peer_user(10),
                    date: 1_700_000_000,
                    reaction: enums::Reaction::Paid,
                },
            ))],
            chats: Vec::new(),
            users: vec![user(10, "Ann", None)],
            next_offset: None,
        };
        let r = reactions_record(&app, 3, &reactions);
        assert_eq!(r["reactions"][0]["peer"]["id"], json!(10));
        assert_eq!(r["reactions"][0]["reaction"], json!("paid"));
        assert_eq!(r["privacy_skipped"], json!(0));
    }

    #[test]
    fn story_files_are_photos_or_videos() {
        use std::path::Path;
        assert_eq!(story_file_kind(Path::new("/a/b.JPG")), Some("photo"));
        assert_eq!(story_file_kind(Path::new("/a/b.png")), Some("photo"));
        assert_eq!(story_file_kind(Path::new("/a/c.mp4")), Some("video"));
        assert_eq!(story_file_kind(Path::new("/a/d.pdf")), None);
        assert_eq!(story_file_kind(Path::new("/a/e.webp")), None);
    }

    #[tokio::test]
    async fn the_peer_argument_goes_through_the_chat_policy() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = app(&dir, None, "-1005, @spam_channel");
        for action in [PolicyAction::Read, PolicyAction::Write] {
            let err = validate_target(
                &blocked,
                None,
                "post_story",
                PEER,
                &json!("@Spam_Channel"),
                action,
            )
            .await
            .unwrap_err();
            assert!(err.contains("TELEGRAM_BLOCKED_CHAT_IDS"), "{err}");
        }
        let allowlisted = app(&dir, Some("-1001"), "");
        let err = validate_target(
            &allowlisted,
            None,
            "post_story",
            PEER,
            &json!(-1002),
            PolicyAction::Write,
        )
        .await
        .unwrap_err();
        assert!(err.contains("TELEGRAM_ALLOWED_CHAT_IDS"), "{err}");
        let ok = validate_target(
            &allowlisted,
            None,
            "post_story",
            PEER,
            &json!(-1001),
            PolicyAction::Write,
        )
        .await;
        assert_eq!(ok, Ok(Target::Id(-1001)));
    }

    /// Calls a story tool through the per-call wrapper, with no account connected.
    async fn call(app: App, tool: &str, arguments: Value) -> ToolOutput {
        let mut reg = ToolRegistry::<App>::new();
        register(&mut reg).unwrap();
        let wrapped = crate::app::with_call_scope(&reg);
        let handler = wrapped.get(tool).unwrap();
        let ctx = ToolContext::new(Arc::new(app), tool);
        handler.call(ctx, args(arguments)).await.unwrap()
    }

    #[tokio::test]
    async fn blocked_peers_and_users_are_refused_before_anything_runs() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = || app(&dir, None, "-5");
        for (tool, arguments) in [
            ("get_stories", json!({"peer": -5})),
            ("get_story", json!({"peer": "-5", "story_ids": [1]})),
            ("download_story_media", json!({"peer": -5, "story_id": 1})),
            ("post_story", json!({"peer": -5, "file_path": "a.jpg"})),
            (
                "post_story",
                json!({"file_path": "a.jpg", "allow_users": [1, -5]}),
            ),
            ("edit_story", json!({"story_id": 1, "disallow_users": [-5]})),
            ("delete_stories", json!({"peer": -5, "story_ids": [1]})),
            ("pin_stories", json!({"peer": -5, "story_ids": [1]})),
            ("get_story_viewers", json!({"peer": -5, "story_id": 1})),
            (
                "react_to_story",
                json!({"peer": -5, "story_id": 1, "emoji": "👍"}),
            ),
            ("mark_stories_read", json!({"peer": -5, "max_id": 1})),
        ] {
            let out = call(blocked(), tool, arguments).await;
            assert!(
                matches!(&out, ToolOutput::Error(t) if t.contains("TELEGRAM_BLOCKED_CHAT_IDS")),
                "{tool}: {out:?}"
            );
        }
    }

    #[tokio::test]
    async fn bad_arguments_are_refused_before_telegram_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let post = json!({
            "file_path": "a.jpg",
            "period": 36,
            "pinned": false,
            "protect_content": false,
            "privacy": "everyone",
        });
        let cases = [
            ("post_story", post, "period"),
            (
                "post_story",
                json!({
                    "file_path": "a.jpg",
                    "period": 24,
                    "pinned": false,
                    "protect_content": false,
                    "privacy": "close_friends",
                    "allow_users": [1],
                }),
                "allow_users",
            ),
            (
                "edit_story",
                json!({"story_id": 1, "file_path": null, "caption": null, "privacy": null}),
                "nothing to change",
            ),
            ("get_story", json!({"story_ids": []}), "at least one"),
            ("delete_stories", json!({"story_ids": [0]}), "positive"),
            (
                "pin_stories",
                json!({"story_ids": [], "pinned": true}),
                "at least one",
            ),
            (
                "react_to_story",
                json!({"peer": 1, "story_id": 1, "emoji": "custom:abc"}),
                "custom reaction",
            ),
            (
                "mark_stories_read",
                json!({"peer": 1, "max_id": 0}),
                "max_id",
            ),
            (
                "get_stories",
                json!({"source": "pinned", "state": "x"}),
                "feed only",
            ),
            (
                "get_story_viewers",
                json!({"story_id": 1, "limit": 0}),
                "limit",
            ),
            (
                "download_story_media",
                json!({"story_id": -1, "file_path": null, "include_metadata": false}),
                "story_id",
            ),
        ];
        for (tool, arguments, needle) in cases {
            let out = call(app(&dir, None, ""), tool, arguments).await;
            assert!(
                matches!(&out, ToolOutput::Error(t) if t.starts_with("Error: ") && t.contains(needle)),
                "{tool}: {out:?}"
            );
        }
    }
}
