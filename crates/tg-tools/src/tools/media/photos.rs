//! `list_photos` and `open_photo`, with their two photo sources: profile photos (`avatars`) and
//! photos sent in the chat (`messages`).

use serde_json::{Map, Value, json};
use tg_client::{Entity, ResolveError};
use tg_core::json::dumps_indent2;
use tg_core::policy::{PolicyAction, topic_outside_message};
use tg_core::sanitize::sanitize_user_content;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, ToolContext, ToolError, ToolOutput};
use tl_api::{enums, functions, types};

use super::content::{Reply, image_block, with_account_content};
use super::{
    Downloadable, allowed_topics, chat_target_arg, download_bytes, files, get_message,
    in_allowed_topics, input_peer_of, peer_ref_of, privacy_reply,
};
use crate::app::{
    App, account_arg, entity_type, error_reply, resolve_entity, validate_target, with_account,
};
use crate::runtime::Account;

const AVATARS: &str = "avatars";
const MESSAGES: &str = "messages";
const SEARCH_DEPTH: i64 = 100;
pub(super) const UNKNOWN_SOURCE: &str =
    "Error: Unknown photo source. Expected one of: avatars, messages.";

/// One retrievable photo and the id that opens it again.
pub(super) struct PhotoRef {
    pub(super) identifier: i64,
    pub(super) photo: enums::Photo,
    is_current: bool,
    taken_at: Option<i32>,
    caption: String,
}

/// The normalized photo source (default `avatars`); `None` for an unknown one.
pub(super) fn validate_source(source: Option<&str>) -> Option<&'static str> {
    let s = source.filter(|s| !s.is_empty()).unwrap_or(AVATARS);
    match tg_core::strconv::lower(tg_core::strconv::strip(s)).as_str() {
        "avatars" => Some(AVATARS),
        "messages" => Some(MESSAGES),
        _ => None,
    }
}

fn current_avatar_id(entity: &Entity) -> Option<i64> {
    match entity {
        Entity::User(u) => match &u.photo {
            Some(enums::UserProfilePhoto::UserProfilePhoto(p)) => Some(p.photo_id),
            _ => None,
        },
        Entity::Chat(enums::Chat::Chat(c)) => match &c.photo {
            enums::ChatPhoto::ChatPhoto(p) => Some(p.photo_id),
            _ => None,
        },
        Entity::Chat(enums::Chat::Channel(c)) => match &c.photo {
            enums::ChatPhoto::ChatPhoto(p) => Some(p.photo_id),
            _ => None,
        },
        Entity::Chat(_) => None,
    }
}

fn photo_id(p: &enums::Photo) -> i64 {
    match p {
        enums::Photo::Photo(p) => p.id,
        enums::Photo::Empty(p) => p.id,
        _ => 0,
    }
}

fn photo_date(p: &enums::Photo) -> Option<i32> {
    match p {
        enums::Photo::Photo(p) => Some(p.date).filter(|d| *d != 0),
        _ => None,
    }
}

/// `Message.photo`: an attached photo or a link preview's photo.
fn message_photo(m: &types::Message) -> Option<enums::Photo> {
    match m.media.as_ref()? {
        enums::MessageMedia::Photo(p) => p.photo.clone(),
        enums::MessageMedia::WebPage(w) => match &w.webpage {
            enums::WebPage::WebPage(page) => page.photo.clone(),
            _ => None,
        },
        _ => None,
    }
}

async fn search(
    acc: &Account,
    entity: &Entity,
    limit: i64,
    filter: enums::MessagesFilter,
) -> Result<Vec<tg_client::Message>, ResolveError> {
    let Some(peer) = peer_ref_of(entity) else {
        return Ok(Vec::new());
    };
    let params = tg_client::IterParams {
        limit: Some(limit),
        filter: Some(filter),
        ..tg_client::IterParams::default()
    };
    acc.client
        .iter_messages(Some(peer), params)
        .await?
        .collect()
        .await
}

/// Up to `limit` photos of the source.
pub(super) async fn list_refs(
    acc: &Account,
    entity: &Entity,
    source: &str,
    limit: i64,
) -> Result<Vec<PhotoRef>, ResolveError> {
    if source == MESSAGES {
        let found = search(
            acc,
            entity,
            limit,
            enums::MessagesFilter::InputMessagesFilterPhotos,
        )
        .await?;
        return Ok(found
            .iter()
            .filter_map(|msg| {
                let m = msg.as_message()?;
                let photo = message_photo(m)?;
                Some(PhotoRef {
                    identifier: i64::from(m.id),
                    photo,
                    is_current: false,
                    taken_at: Some(m.date).filter(|d| *d != 0),
                    caption: m.message.clone(),
                })
            })
            .collect());
    }
    let current = current_avatar_id(entity);
    if matches!(entity, Entity::User(_)) {
        let peer = input_peer_of(acc, entity).await?;
        let user = tg_client::entity::input_user_of(&peer)
            .ok_or_else(|| super::local("Cannot cast the entity to InputUser."))?;
        let answer = acc
            .client
            .invoke(&functions::photos::GetUserPhotos {
                user_id: user,
                offset: 0,
                max_id: 0,
                limit: i32::try_from(limit).unwrap_or(i32::MAX),
            })
            .await?;
        let photos = match answer {
            enums::photos::Photos::Photos(p) => p.photos,
            enums::photos::Photos::Slice(p) => p.photos,
            _ => Vec::new(),
        };
        return Ok(photos
            .into_iter()
            .map(|p| PhotoRef {
                identifier: photo_id(&p),
                is_current: Some(photo_id(&p)) == current,
                taken_at: photo_date(&p),
                photo: p,
                caption: String::new(),
            })
            .collect());
    }
    let found = search(
        acc,
        entity,
        limit,
        enums::MessagesFilter::InputMessagesFilterChatPhotos,
    )
    .await?;
    Ok(found
        .iter()
        .filter_map(|msg| {
            let s = msg.as_service()?;
            let photo = match &s.action {
                enums::MessageAction::ChatEditPhoto(a) => a.photo.clone(),
                enums::MessageAction::SuggestProfilePhoto(a) => a.photo.clone(),
                _ => return None,
            };
            Some(PhotoRef {
                identifier: photo_id(&photo),
                is_current: Some(photo_id(&photo)) == current,
                taken_at: Some(s.date).filter(|d| *d != 0),
                photo,
                caption: String::new(),
            })
        })
        .collect())
}

/// One photo by id: a message photo directly, a profile photo among the latest `SEARCH_DEPTH`;
/// without an id the current profile photo (else the first).
async fn find_ref(
    acc: &Account,
    entity: &Entity,
    source: &str,
    identifier: Option<i64>,
) -> Result<Option<PhotoRef>, ResolveError> {
    if source == MESSAGES
        && let Some(id) = identifier
    {
        let Some(msg) = get_message(acc, entity, i32::try_from(id).unwrap_or(i32::MAX)).await?
        else {
            return Ok(None);
        };
        let Some(m) = msg.as_message() else {
            return Ok(None);
        };
        if !matches!(m.media, Some(enums::MessageMedia::Photo(_))) {
            return Ok(None);
        }
        return Ok(message_photo(m).map(|photo| PhotoRef {
            identifier: i64::from(m.id),
            photo,
            is_current: false,
            taken_at: Some(m.date).filter(|d| *d != 0),
            caption: m.message.clone(),
        }));
    }
    let refs = list_refs(acc, entity, source, SEARCH_DEPTH).await?;
    if refs.is_empty() {
        return Ok(None);
    }
    let Some(identifier) = identifier else {
        let current = refs.iter().position(|r| r.is_current).unwrap_or(0);
        return Ok(refs.into_iter().nth(current));
    };
    Ok(refs.into_iter().find(|r| r.identifier == identifier))
}

fn describe(r: &PhotoRef) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(r.identifier));
    out.insert(
        "date".into(),
        r.taken_at
            .map_or(Value::Null, |d| Value::String(isoformat_utc(i64::from(d)))),
    );
    out.insert("is_current".into(), Value::Bool(r.is_current));
    if !r.caption.is_empty() {
        out.insert(
            "caption".into(),
            Value::String(sanitize_user_content(Some(&r.caption), 256, false)),
        );
    }
    Value::Object(out)
}

pub(super) async fn list_photos(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "list_photos";
    let app = ctx.state();
    let source: Option<String> = args.get("source")?;
    let limit: i64 = args.get("limit")?;
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        let source = source.clone();
        async move {
            let target = match validate_target(
                ctx.state(),
                Some(&acc),
                TOOL,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Read,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let Some(source) = validate_source(source.as_deref()) else {
                return Ok(UNKNOWN_SOURCE.into());
            };
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let refs = list_refs(&acc, &entity, source, limit).await?;
                let photos: Vec<Value> = refs.iter().map(describe).collect();
                Ok::<_, ResolveError>(json!({
                    "chat_id": entity.marked_id(),
                    "type": entity_type(&entity),
                    "source": source,
                    "count": refs.len(),
                    "photos": photos,
                }))
            };
            Ok(match run.await {
                Ok(v) => dumps_indent2(&v).unwrap_or_default(),
                Err(e) => error_reply(TOOL, &e),
            })
        }
    }))
    .await
}

pub(super) async fn open_photo(ctx: ToolContext<App>, args: Args) -> Result<ToolOutput, ToolError> {
    const TOOL: &str = "open_photo";
    let app = ctx.state();
    let photo_id: Option<i64> = args.get("photo_id")?;
    let message_id: Option<i64> = args.get("message_id")?;
    let save_path: Option<String> = args.get("save_path")?;
    Box::pin(with_account_content(app, account_arg(&args), |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        let save_path = save_path.clone();
        async move {
            let app = ctx.state();
            let target = match validate_target(
                app,
                Some(&acc),
                TOOL,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Read,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(Reply::Text(text)),
            };
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let topics = allowed_topics(app, &target, &entity);
                if let (Some(id), Some(topics)) = (message_id, topics.as_ref()) {
                    let posted =
                        get_message(&acc, &entity, i32::try_from(id).unwrap_or(i32::MAX)).await?;
                    if let Some(posted) = posted
                        && !in_allowed_topics(&posted, Some(topics))
                    {
                        let text = topic_outside_message(&target, topics, &format!("Message {id}"));
                        return Ok(Reply::Text(privacy_reply(TOOL, &text)));
                    }
                }
                let (source, wanted) = match message_id {
                    Some(id) => (MESSAGES, Some(id)),
                    None => (AVATARS, photo_id),
                };
                let Some(reference) = find_ref(&acc, &entity, source, wanted).await? else {
                    let tail = match wanted {
                        Some(id) if id != 0 => format!(" with id {id}."),
                        _ => ".".to_owned(),
                    };
                    return Ok(Reply::Text(format!(
                        "Error: No {source} photo found for chat {target}{tail}"
                    )));
                };
                let failed =
                    || format!("Error: Download failed for photo {}.", reference.identifier);

                let enums::Photo::Photo(photo) = &reference.photo else {
                    return Ok(Reply::Text(failed()));
                };
                let bytes = match download_bytes(
                    &acc.client,
                    &Downloadable::Photo((**photo).clone()),
                    None,
                )
                .await
                {
                    Ok(Some((b, _))) if !b.is_empty() => b,
                    Ok(_) | Err(super::DownloadError::TooLarge) => {
                        return Ok(Reply::Text(failed()));
                    }
                    Err(super::DownloadError::Failed(e)) => return Err(e),
                };
                if let Some(raw) = save_path.as_deref().filter(|p| !p.is_empty()) {
                    let default = format!("telegram_photo_{}.jpg", reference.identifier);
                    let kept = match files::writable(&ctx, Some(raw), &default, TOOL).await {
                        Ok(p) => p,
                        Err(text) => return Ok(Reply::Text(text)),
                    };
                    std::fs::write(&kept, &bytes).map_err(|e| super::local(e.to_string()))?;
                }
                Ok::<_, ResolveError>(Reply::Blocks(vec![image_block(&bytes, "jpeg")]))
            };
            Ok(match run.await {
                Ok(reply) => reply,
                Err(e) => Reply::Text(error_reply(TOOL, &e)),
            })
        }
    }))
    .await
}
