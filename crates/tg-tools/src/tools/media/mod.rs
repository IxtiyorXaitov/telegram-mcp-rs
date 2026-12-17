//! Media tools: sending, downloading and viewing files, photos and videos.

pub(crate) mod caption;
pub(crate) mod content;
mod document;
pub(crate) mod files;
mod mp4;
mod photos;
mod sheet;
pub(crate) mod transfer;
pub(crate) mod util;
mod video;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use tg_client::{Entity, PeerRef, ResolveError};
use tg_core::errors::{CodePrefix, ErrorCategory, Failure, format_error};
use tg_core::json::{dumps, dumps_indent2};
use tg_core::policy::{PolicyAction, topic_outside_message};
use tg_core::sanitize::sanitize_name;
use tg_core::strconv::WideInt;
use tg_core::time::{DateTime, ScheduleDate, parse_schedule_date};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::runtime::TlReflect;
use tl_api::{enums, functions, types};

use self::caption::{CaptionFormat, caption_format, render_caption};
use self::transfer::{DownloadError, Remote, Thumb, Uploaded, pick_thumb, random_long};
use self::util::{Sha256, guess_extension, guess_type, splitext_ext};
use crate::app::{
    App, Target, account_arg, core_entity, error_reply, resolve_entity, validate_target,
    with_account,
};
use crate::runtime::{Account, TgClient};

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("send_file", send_file)?;
    reg.register("send_album", send_album)?;
    reg.register("edit_message_media", edit_message_media)?;
    reg.register("download_media", download_media)?;
    reg.register("send_voice", send_voice)?;
    reg.register("upload_file", upload_file)?;
    reg.register("get_media_info", get_media_info)?;
    reg.register("get_sticker_sets", get_sticker_sets)?;
    reg.register("send_sticker", send_sticker)?;
    reg.register("get_gif_search", get_gif_search)?;
    reg.register("send_gif", send_gif)?;
    reg.register("list_photos", photos::list_photos)?;
    reg.register("open_photo", photos::open_photo)?;
    reg.register("inspect_document", document::inspect_document)?;
    reg.register("prepare_upload", document::prepare_upload)?;
    reg.register("get_photo_sheet", sheet::get_photo_sheet)?;
    reg.register("view_video", video::view_video)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// An error that is not an RPC failure.
pub(crate) fn local(message: impl Into<String>) -> ResolveError {
    ResolveError::NotFound(message.into())
}

fn now() -> DateTime {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    DateTime::utc(
        i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        d.subsec_micros(),
    )
}

/// The `schedule_date` argument as a date; `Ok(None)` when it is absent.
fn schedule_arg(args: &Args) -> Result<Option<DateTime>, String> {
    let shown;
    let value = match args.raw("schedule_date") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => {
            ScheduleDate::Timestamp(n.as_i64().map_or(i128::MAX, i128::from))
        }
        Some(Value::Bool(b)) => ScheduleDate::Timestamp(i128::from(*b)),
        Some(Value::String(s)) => ScheduleDate::Text(s),
        Some(other) => {
            shown = other.to_string();
            ScheduleDate::Text(&shown)
        }
    };
    parse_schedule_date(&value, now()).map(Some)
}

fn unix_of(dt: &DateTime) -> i32 {
    i32::try_from(dt.msg_timestamp()).unwrap_or(i32::MAX)
}

const BLOCKED_MESSAGE_DATA: &str = "Message data is restricted by TELEGRAM_BLOCKED_CHAT_IDS.";

/// The privacy-category error reply of a tool that refuses a chat.
fn privacy_reply(tool: &str, message: &str) -> String {
    format_error(
        tool,
        &Failure::AccessDenied {
            public_message: Some(message.to_owned()),
        },
        CodePrefix::Category(ErrorCategory::Privacy),
        Some(message),
        |_, _| String::new(),
    )
    .text
}

/// The input peer of a resolved entity.
pub(crate) async fn input_peer_of(
    acc: &Account,
    entity: &Entity,
) -> Result<enums::InputPeer, ResolveError> {
    if let Some(p) = entity.input_peer() {
        return Ok(p);
    }
    let (kind, id) = entity
        .peer()
        .ok_or_else(|| local("Cannot cast the entity to any kind of InputPeer."))?;
    acc.client.get_input_entity(PeerRef::Peer(kind, id)).await
}

fn peer_ref_of(entity: &Entity) -> Option<PeerRef<'static>> {
    entity.peer().map(|(k, id)| PeerRef::Peer(k, id))
}

/// Fetches one message by id; `Ok(None)` when it does not exist.
async fn get_message(
    acc: &Account,
    entity: &Entity,
    message_id: i32,
) -> Result<Option<tg_client::Message>, ResolveError> {
    let Some(peer) = peer_ref_of(entity) else {
        return Ok(None);
    };
    let found = acc
        .client
        .get_messages_by_id(Some(peer), &[message_id])
        .await?;
    Ok(found.into_iter().next().flatten().filter(|m| !m.is_empty()))
}

/// The forum topic of a message: the topic root it replies under, else 1 (General).
fn message_topic_id(m: &types::Message) -> i64 {
    if let Some(enums::MessageReplyHeader::MessageReplyHeader(h)) = &m.reply_to
        && h.forum_topic
    {
        return i64::from(h.reply_to_top_id.or(h.reply_to_msg_id).unwrap_or(0));
    }
    1
}

/// Whether a message sits in one of the allowed topics (always true without a limit).
fn in_allowed_topics(msg: &tg_client::Message, topics: Option<&BTreeSet<WideInt>>) -> bool {
    let Some(topics) = topics else {
        return true;
    };
    let topic = if let Some(m) = msg.as_message() {
        message_topic_id(m)
    } else if let Some(s) = msg.as_service() {
        if matches!(s.action, enums::MessageAction::TopicCreate(_)) {
            i64::from(s.id)
        } else if let Some(enums::MessageReplyHeader::MessageReplyHeader(h)) = &s.reply_to
            && h.forum_topic
        {
            i64::from(h.reply_to_top_id.or(h.reply_to_msg_id).unwrap_or(0))
        } else {
            1
        }
    } else {
        return false;
    };
    topics.contains(&WideInt::Small(topic))
}

fn allowed_topics(app: &App, target: &Target, entity: &Entity) -> Option<BTreeSet<WideInt>> {
    let core = core_entity(entity);
    app.policy.allowed_topics(Some(target.ident()), Some(&core))
}

/// `random_id`s mapped back to the sent message ids.
fn sent_ids(result: &enums::Updates, random_ids: &[i64]) -> Vec<Option<i32>> {
    let updates: &[enums::Update] = match result {
        enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        enums::Updates::UpdateShortSentMessage(s) => {
            return random_ids.iter().map(|_| Some(s.id)).collect();
        }
        _ => return random_ids.iter().map(|_| None).collect(),
    };
    let mut by_random = HashMap::new();
    let mut seen = HashSet::new();
    let id_of = |m: &enums::Message| match m {
        enums::Message::Message(m) => m.id,
        enums::Message::Service(m) => m.id,
        enums::Message::Empty(m) => m.id,
        _ => 0,
    };
    for u in updates {
        match u {
            enums::Update::MessageID(u) => {
                by_random.insert(u.random_id, u.id);
            }
            enums::Update::NewMessage(u) => {
                seen.insert(id_of(&u.message));
            }
            enums::Update::NewChannelMessage(u) => {
                seen.insert(id_of(&u.message));
            }
            enums::Update::NewScheduledMessage(u) => {
                seen.insert(id_of(&u.message));
            }
            _ => {}
        }
    }
    random_ids
        .iter()
        .map(|r| by_random.get(r).copied().filter(|id| seen.contains(id)))
        .collect()
}

/// Adds a `MessageIDs: [...]` line to the reply when messages were sent.
fn append_ids(text: String, ids: &[Option<i32>]) -> String {
    if ids.is_empty() {
        return text;
    }
    format!("{text}\nMessageIDs: {}", dumps(ids).unwrap_or_default())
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

/// Common options of a send.
#[derive(Clone, Default)]
struct SendOpts {
    reply_to: Option<i32>,
    silent: bool,
    schedule: Option<i32>,
}

/// `messages.sendMedia` plus the id of the sent message.
async fn send_media(
    client: &TgClient,
    peer: &enums::InputPeer,
    media: enums::InputMedia,
    text: String,
    entities: Vec<enums::MessageEntity>,
    opts: &SendOpts,
) -> Result<Vec<Option<i32>>, ResolveError> {
    let random_id = random_long();
    let req = functions::messages::SendMedia {
        silent: opts.silent,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        peer: peer.clone(),
        reply_to: reply_to(opts.reply_to),
        media,
        message: text,
        random_id,
        reply_markup: None,
        entities: Some(entities),
        schedule_date: opts.schedule,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
    };
    let result = client.invoke(&req).await?;
    client.feed_own_updates(&result);
    Ok(sent_ids(&result, &[random_id]))
}

/// Whether the extension starts with `.png`, `.jpg` or `.jpeg` (any case): such files are sent
/// as photos.
fn is_image_name(name: &str) -> bool {
    let ext = splitext_ext(name).to_lowercase();
    ext.starts_with(".png") || ext.starts_with(".jpg") || ext.starts_with(".jpeg")
}

fn attribute_kind(a: &enums::DocumentAttribute) -> u8 {
    match a {
        enums::DocumentAttribute::ImageSize(_) => 0,
        enums::DocumentAttribute::Animated => 1,
        enums::DocumentAttribute::Sticker(_) => 2,
        enums::DocumentAttribute::Video(_) => 3,
        enums::DocumentAttribute::Audio(_) => 4,
        enums::DocumentAttribute::Filename(_) => 5,
        enums::DocumentAttribute::HasStickers => 6,
        enums::DocumentAttribute::CustomEmoji(_) => 7,
        _ => 8,
    }
}

fn filename_attribute(name: &str) -> enums::DocumentAttribute {
    enums::DocumentAttribute::Filename(Box::new(types::DocumentAttributeFilename {
        file_name: name.to_owned(),
    }))
}

/// The document attributes and MIME type of a file to upload, from its name and the extra
/// attributes (no metadata is read from the file).
fn get_attributes(
    name: &str,
    extra: &[enums::DocumentAttribute],
    force_document: bool,
    voice_note: bool,
) -> (Vec<enums::DocumentAttribute>, String) {
    let mime = guess_type(name);
    let base = Path::new(name)
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut attrs = vec![filename_attribute(&base)];
    let ext_mime = guess_type(&format!("a{}", splitext_ext(name))).unwrap_or("");
    if !force_document && !splitext_ext(name).is_empty() && ext_mime.starts_with("video/") {
        attrs.push(enums::DocumentAttribute::Video(Box::new(
            types::DocumentAttributeVideo {
                round_message: false,
                supports_streaming: false,
                nosound: false,
                duration: 0.0,
                w: 1,
                h: 1,
                preload_prefix_size: None,
                video_start_ts: None,
                video_codec: None,
            },
        )));
    }
    if voice_note {
        attrs.push(enums::DocumentAttribute::Audio(Box::new(
            types::DocumentAttributeAudio {
                voice: true,
                duration: 0,
                title: None,
                performer: None,
                waveform: None,
            },
        )));
    }
    for a in extra {
        let kind = attribute_kind(a);
        if let Some(slot) = attrs.iter_mut().find(|x| attribute_kind(x) == kind) {
            *slot = a.clone();
        } else {
            attrs.push(a.clone());
        }
    }
    (attrs, mime.unwrap_or("application/octet-stream").to_owned())
}

/// How a local file becomes media.
#[derive(Default)]
struct FileOpts {
    force_document: bool,
    voice_note: bool,
    nosound_video: bool,
    attributes: Vec<enums::DocumentAttribute>,
    part_kb: Option<u64>,
}

/// Uploads the file and builds the media.
async fn file_to_media(
    client: &TgClient,
    path: &Path,
    opts: &FileOpts,
) -> Result<(enums::InputMedia, Uploaded), ResolveError> {
    let name = path.to_string_lossy().into_owned();
    let is_image = is_image_name(&name);
    let as_image = is_image && !opts.force_document;
    let uploaded = transfer::upload_file(client, path, opts.part_kb).await?;
    if as_image {
        let media = enums::InputMedia::UploadedPhoto(Box::new(types::InputMediaUploadedPhoto {
            spoiler: false,
            live_photo: false,
            file: uploaded.file.clone(),
            stickers: None,
            ttl_seconds: None,
            video: None,
        }));
        return Ok((media, uploaded));
    }
    let force = opts.force_document && !is_image;
    let (attributes, mime_type) = get_attributes(&name, &opts.attributes, force, opts.voice_note);
    let media = enums::InputMedia::UploadedDocument(Box::new(types::InputMediaUploadedDocument {
        nosound_video: opts.nosound_video && mime_type.starts_with("video/"),
        force_file: force,
        spoiler: false,
        live_photo: false,
        file: uploaded.file.clone(),
        thumb: None,
        mime_type,
        attributes,
        stickers: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    }));
    Ok((media, uploaded))
}

/// `messages.uploadMedia`, then the uploaded photo or document as input media (album items).
async fn upload_media(
    client: &TgClient,
    peer: &enums::InputPeer,
    media: enums::InputMedia,
) -> Result<enums::InputMedia, ResolveError> {
    let answer = client
        .invoke(&functions::messages::UploadMedia {
            business_connection_id: None,
            peer: peer.clone(),
            media,
        })
        .await?;
    match answer {
        enums::MessageMedia::Photo(p) => match &p.photo {
            Some(enums::Photo::Photo(photo)) => {
                Ok(enums::InputMedia::Photo(Box::new(types::InputMediaPhoto {
                    spoiler: false,
                    live_photo: false,
                    id: enums::InputPhoto::InputPhoto(Box::new(types::InputPhoto {
                        id: photo.id,
                        access_hash: photo.access_hash,
                        file_reference: photo.file_reference.clone(),
                    })),
                    ttl_seconds: None,
                    video: None,
                })))
            }
            _ => Err(local("Cannot use the uploaded photo as input media.")),
        },
        enums::MessageMedia::Document(d) => match &d.document {
            Some(enums::Document::Document(doc)) => Ok(enums::InputMedia::Document(Box::new(
                types::InputMediaDocument {
                    spoiler: false,
                    id: enums::InputDocument::InputDocument(Box::new(types::InputDocument {
                        id: doc.id,
                        access_hash: doc.access_hash,
                        file_reference: doc.file_reference.clone(),
                    })),
                    video_cover: None,
                    video_timestamp: None,
                    ttl_seconds: None,
                    query: None,
                },
            ))),
            _ => Err(local("Cannot use the uploaded document as input media.")),
        },
        _ => Err(local("Cannot use the uploaded media as input media.")),
    }
}

fn chat_target_arg(args: &Args) -> Value {
    args.raw("chat_id").cloned().unwrap_or(Value::Null)
}

fn opt_i32(args: &Args, name: &str) -> Result<Option<i32>, ToolError> {
    let v: Option<i64> = args.get(name)?;
    Ok(v.map(|v| i32::try_from(v).unwrap_or(i32::MAX)))
}

// ---------------------------------------------------------------------------------------------
// send_file / send_album
// ---------------------------------------------------------------------------------------------

async fn send_file(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_file";
    let app = ctx.state();
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        async move {
            let target = match validate_target(
                ctx.state(),
                Some(&acc),
                TOOL,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Write,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            match args.raw("file_path") {
                Some(Value::Array(items)) => {
                    let file_name: Option<String> = args.get("file_name")?;
                    if file_name.is_some_and(|n| !n.is_empty()) {
                        return Ok(
                            "Error: file_name applies to a single file, not to a media group."
                                .into(),
                        );
                    }
                    let paths: Vec<String> = items
                        .iter()
                        .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                        .collect();
                    let force: bool = args.get("force_document")?;
                    send_album_inner(&ctx, &acc, &target, &args, &paths, force, TOOL).await
                }
                _ => send_single(&ctx, &acc, &target, &args).await,
            }
        }
    }))
    .await
}

async fn send_single(
    ctx: &ToolContext<App>,
    acc: &Arc<Account>,
    target: &Target,
    args: &Args,
) -> Result<String, ToolError> {
    const TOOL: &str = "send_file";
    let file_path: String = args.get("file_path")?;
    let caption: Option<String> = args.get("caption")?;
    let parse_mode: Option<String> = args.get("parse_mode")?;
    let force_document: bool = args.get("force_document")?;
    let silent: bool = args.get("silent")?;
    let file_name: Option<String> = args.get("file_name")?;
    let topic_id = opt_i32(args, "topic_id")?;
    let dt = match schedule_arg(args) {
        Ok(dt) => dt,
        Err(text) => return Ok(text),
    };
    let format = match caption_format(
        caption.as_deref(),
        parse_mode.as_deref(),
        args.raw("custom_emojis").filter(|v| !v.is_null()),
    ) {
        Ok(f) => f,
        Err(text) => return Ok(text),
    };
    let safe_path = match files::readable(ctx, &file_path, TOOL).await {
        Ok(p) => p,
        Err(text) => return Ok(text),
    };
    let run = async {
        let large = force_document && files::file_size(&safe_path) > 10 * 1024 * 1024;
        let entity = resolve_entity(acc, target).await?;
        let peer = input_peer_of(acc, &entity).await?;
        let mut attributes = Vec::new();
        if !force_document && let Some(v) = mp4::video_send_attributes(&safe_path) {
            attributes.push(v);
        }
        if let Some(name) = file_name.as_deref().filter(|n| !n.is_empty()) {
            attributes.push(filename_attribute(name));
        }
        let opts = FileOpts {
            force_document,
            attributes,
            part_kb: large.then_some(512),
            ..FileOpts::default()
        };
        let (text, entities) =
            render_caption(&acc.client, caption.as_deref().unwrap_or(""), &format).await?;
        let (media, _) = file_to_media(&acc.client, &safe_path, &opts).await?;
        let send = SendOpts {
            reply_to: topic_id,
            silent,
            schedule: dt.as_ref().map(unix_of),
        };
        send_media(&acc.client, &peer, media, text, entities, &send).await
    };
    match run.await {
        Ok(ids) => {
            let shown = safe_path.display();
            let text = match &dt {
                Some(dt) => format!(
                    "File from {shown} scheduled for {} in chat {target}.",
                    dt.isoformat()
                ),
                None => format!("File sent to chat {target} from {shown}."),
            };
            Ok(append_ids(text, &ids))
        }
        Err(e) => Ok(error_reply(TOOL, &e)),
    }
}

/// The media of one album item: a video document when video attributes are given, a photo for
/// an image MIME type, else a plain document.
fn album_media_item(
    path: &Path,
    uploaded: &Uploaded,
    video: Option<enums::DocumentAttribute>,
) -> enums::InputMedia {
    let name = path.to_string_lossy();
    let mime_type = guess_type(&name)
        .unwrap_or("application/octet-stream")
        .to_owned();
    let filename = filename_attribute(&uploaded.name);
    let document = |attributes, nosound_video| {
        enums::InputMedia::UploadedDocument(Box::new(types::InputMediaUploadedDocument {
            nosound_video,
            force_file: false,
            spoiler: false,
            live_photo: false,
            file: uploaded.file.clone(),
            thumb: None,
            mime_type: mime_type.clone(),
            attributes,
            stickers: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }))
    };
    if let Some(v) = video {
        return document(vec![filename, v], true);
    }
    if mime_type.starts_with("image/") {
        return enums::InputMedia::UploadedPhoto(Box::new(types::InputMediaUploadedPhoto {
            spoiler: false,
            live_photo: false,
            file: uploaded.file.clone(),
            stickers: None,
            ttl_seconds: None,
            video: None,
        }));
    }
    document(vec![filename], false)
}

async fn send_album_inner(
    ctx: &ToolContext<App>,
    acc: &Arc<Account>,
    target: &Target,
    args: &Args,
    file_paths: &[String],
    force_document: bool,
    tool: &str,
) -> Result<String, ToolError> {
    let caption: Option<String> = args.get("caption")?;
    let parse_mode: Option<String> = args.get("parse_mode")?;
    let silent: bool = args.get("silent")?;
    let topic_id = opt_i32(args, "topic_id")?;
    if !(2..=10).contains(&file_paths.len()) {
        return Ok("Error: Albums must contain between 2 and 10 files.".into());
    }
    let dt = match schedule_arg(args) {
        Ok(dt) => dt,
        Err(text) => return Ok(text),
    };
    let format = match caption_format(
        caption.as_deref(),
        parse_mode.as_deref(),
        args.raw("custom_emojis").filter(|v| !v.is_null()),
    ) {
        Ok(f) => f,
        Err(text) => return Ok(text),
    };
    let mut safe_paths: Vec<PathBuf> = Vec::with_capacity(file_paths.len());
    for raw in file_paths {
        match files::readable(ctx, raw, "send_file").await {
            Ok(p) => safe_paths.push(p),
            Err(text) => return Ok(text),
        }
    }
    let run = async {
        let entity = resolve_entity(acc, target).await?;
        let peer = input_peer_of(acc, &entity).await?;
        let videos: Option<Vec<Option<enums::DocumentAttribute>>> = (!force_document).then(|| {
            safe_paths
                .iter()
                .map(|p| mp4::video_send_attributes(p))
                .collect()
        });
        let (text, entities) =
            render_caption(&acc.client, caption.as_deref().unwrap_or(""), &format).await?;
        let mut multi = Vec::with_capacity(safe_paths.len());
        let custom = videos
            .as_ref()
            .is_some_and(|v| v.iter().any(Option::is_some));
        for (i, path) in safe_paths.iter().enumerate() {
            let media = if custom {
                let uploaded = transfer::upload_file(&acc.client, path, None).await?;
                let video = videos.as_ref().and_then(|v| v.get(i).cloned()).flatten();
                album_media_item(path, &uploaded, video)
            } else {
                let opts = FileOpts {
                    force_document,
                    nosound_video: true,
                    ..FileOpts::default()
                };
                file_to_media(&acc.client, path, &opts).await?.0
            };
            let media = match media {
                m @ (enums::InputMedia::UploadedPhoto(_)
                | enums::InputMedia::UploadedDocument(_)) => {
                    upload_media(&acc.client, &peer, m).await?
                }
                other => other,
            };
            let (message, item_entities) = if i == 0 {
                (text.clone(), Some(entities.clone()))
            } else {
                (String::new(), None)
            };
            multi.push(enums::InputSingleMedia::InputSingleMedia(Box::new(
                types::InputSingleMedia {
                    media,
                    random_id: random_long(),
                    message,
                    entities: item_entities,
                },
            )));
        }
        let random_ids: Vec<i64> = multi
            .iter()
            .map(|m| {
                let enums::InputSingleMedia::InputSingleMedia(m) = m else {
                    return 0;
                };
                m.random_id
            })
            .collect();
        let req = functions::messages::SendMultiMedia {
            silent,
            background: false,
            clear_draft: false,
            noforwards: false,
            update_stickersets_order: false,
            invert_media: false,
            allow_paid_floodskip: false,
            peer: peer.clone(),
            reply_to: reply_to(topic_id),
            multi_media: multi,
            schedule_date: dt.as_ref().map(unix_of),
            send_as: None,
            quick_reply_shortcut: None,
            effect: None,
            allow_paid_stars: None,
        };
        let result = acc.client.invoke(&req).await?;
        acc.client.feed_own_updates(&result);
        Ok::<_, ResolveError>(sent_ids(&result, &random_ids))
    };
    match run.await {
        Ok(ids) => {
            let n = safe_paths.len();
            let text = match &dt {
                Some(dt) => format!(
                    "Album of {n} files scheduled for {} in chat {target}.",
                    dt.isoformat()
                ),
                None => format!("Album sent to chat {target} with {n} files."),
            };
            Ok(append_ids(text, &ids))
        }
        Err(e) => Ok(error_reply(tool, &e)),
    }
}

async fn send_album(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_album";
    let app = ctx.state();
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        async move {
            let target = match validate_target(
                ctx.state(),
                Some(&acc),
                TOOL,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Write,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let Some(Value::Array(items)) = args.raw("file_paths") else {
                return Ok("Error: file_paths must be a list of file paths.".into());
            };
            let paths: Vec<String> = items
                .iter()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                .collect();
            send_album_inner(&ctx, &acc, &target, &args, &paths, false, TOOL).await
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// edit_message_media
// ---------------------------------------------------------------------------------------------

async fn edit_message_media(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "edit_message_media";
    let app = ctx.state();
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        async move {
            let target = match validate_target(
                ctx.state(),
                Some(&acc),
                TOOL,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Write,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let message_id: i64 = args.get("message_id")?;
            let id = i32::try_from(message_id).unwrap_or(i32::MAX);
            let file_path: String = args.get("file_path")?;
            let caption: Option<String> = args.get("caption")?;
            let parse_mode: Option<String> = args.get("parse_mode")?;
            let safe_path = match files::readable(&ctx, &file_path, TOOL).await {
                Ok(p) => p,
                Err(text) => return Ok(text),
            };
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let Some(current) = get_message(&acc, &entity, id).await? else {
                    return Ok(Err(format!(
                        "Error: Message {message_id} not found in chat {target}."
                    )));
                };
                let (current_text, current_entities) = current.as_message().map_or_else(
                    || (String::new(), Vec::new()),
                    |m| (m.message.clone(), m.entities.clone().unwrap_or_default()),
                );
                let mut attributes = Vec::new();
                if let Some(v) = mp4::video_send_attributes(&safe_path) {
                    attributes.push(v);
                }
                let (text, entities) = if let Some(caption) = &caption {
                    let format = match caption_format(Some(caption), parse_mode.as_deref(), None) {
                        Ok(f) => f,
                        Err(text) => return Ok(Err(text)),
                    };
                    render_caption(&acc.client, caption, &format).await?
                } else {
                    (current_text, current_entities)
                };
                let peer = input_peer_of(&acc, &entity).await?;
                let opts = FileOpts {
                    attributes,
                    ..FileOpts::default()
                };
                let (media, _) = file_to_media(&acc.client, &safe_path, &opts).await?;
                let req = functions::messages::EditMessage {
                    no_webpage: false,
                    invert_media: false,
                    peer,
                    id,
                    message: Some(text),
                    media: Some(media),
                    reply_markup: None,
                    entities: Some(entities),
                    schedule_date: None,
                    schedule_repeat_period: None,
                    quick_reply_shortcut_id: None,
                    rich_message: None,
                };
                let result = acc.client.invoke(&req).await?;
                acc.client.feed_own_updates(&result);
                Ok::<_, ResolveError>(Ok(()))
            };
            match run.await {
                Ok(Ok(())) => Ok(format!("Media in message {message_id} replaced.")),
                Ok(Err(text)) => Ok(text),
                Err(ResolveError::Rpc(tg_client::Error::Rpc(rpc)))
                    if rpc.message == "MESSAGE_NOT_MODIFIED" =>
                {
                    Ok(format!(
                        "Message {message_id} not modified: the media and caption are unchanged."
                    ))
                }
                Err(e) => Ok(error_reply(TOOL, &e)),
            }
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// download_media
// ---------------------------------------------------------------------------------------------

/// Something `download_media` can fetch: a message's media or a rich post's photo/document.
pub(crate) enum Downloadable {
    Photo(types::Photo),
    Document(types::Document),
}

impl Downloadable {
    fn declared_size(&self) -> Option<i64> {
        match self {
            Self::Document(d) => Some(d.size).filter(|s| *s >= 0),
            Self::Photo(_) => None,
        }
    }
}

/// The media blocks of a rich post, resolved against its pools.
fn rich_message_media(m: &types::Message) -> Vec<(i64, Option<RichMedia>)> {
    let Some(enums::RichMessage::RichMessage(rich)) = &m.rich_message else {
        return Vec::new();
    };
    if rich.blocks.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(&'static str, i64)> = Vec::new();
    for block in &rich.blocks {
        walk_rich(&block.reflect(), &mut found);
    }
    found
        .into_iter()
        .map(|(pool, id)| {
            let media = if pool == "photos" {
                rich.photos.iter().find_map(|p| match p {
                    enums::Photo::Photo(p) if p.id == id => Some(RichMedia::Photo((**p).clone())),
                    enums::Photo::Empty(e) if e.id == id => Some(RichMedia::Empty),
                    _ => None,
                })
            } else {
                rich.documents.iter().find_map(|d| match d {
                    enums::Document::Document(d) if d.id == id => {
                        Some(RichMedia::Document((**d).clone()))
                    }
                    enums::Document::Empty(e) if e.id == id => Some(RichMedia::Empty),
                    _ => None,
                })
            };
            (id, media)
        })
        .collect()
}

/// A resolved rich media object.
enum RichMedia {
    Photo(types::Photo),
    Document(types::Document),
    /// `photoEmpty` / `documentEmpty`.
    Empty,
}

impl RichMedia {
    fn record(&self) -> Value {
        match self {
            Self::Photo(p) => photo_record(p),
            Self::Document(d) => document_record(d),
            Self::Empty => json!({ "type": "unavailable" }),
        }
    }
}

/// A message's media as JSON: its kind and what a reader needs (sizes, duration, names).
fn media_record(media: &enums::MessageMedia) -> Value {
    use enums::MessageMedia as M;
    let text = |t: &enums::TextWithEntities| match t {
        enums::TextWithEntities::TextWithEntities(t) => t.text.clone(),
        _ => String::new(),
    };
    let mut out = match media {
        M::Photo(p) => {
            let mut v = match &p.photo {
                Some(enums::Photo::Photo(photo)) => photo_record(photo),
                _ => json!({ "type": "photo", "available": false }),
            };
            if p.spoiler {
                v["spoiler"] = json!(true);
            }
            if let Some(ttl) = p.ttl_seconds {
                v["self_destruct_seconds"] = json!(ttl);
            }
            v
        }
        M::Document(d) => {
            let mut v = match &d.document {
                Some(enums::Document::Document(doc)) => document_record(doc),
                _ => json!({ "type": "document", "available": false }),
            };
            if d.spoiler {
                v["spoiler"] = json!(true);
            }
            if let Some(ttl) = d.ttl_seconds {
                v["self_destruct_seconds"] = json!(ttl);
            }
            v
        }
        M::Contact(c) => json!({
            "type": "contact",
            "first_name": c.first_name,
            "last_name": c.last_name,
            "phone_number": c.phone_number,
            "user_id": (c.user_id != 0).then_some(c.user_id),
        }),
        M::Geo(g) => geo_record("location", &g.geo),
        M::GeoLive(g) => geo_record("live_location", &g.geo),
        M::Venue(v) => {
            let mut out = geo_record("venue", &v.geo);
            out["title"] = json!(v.title);
            out["address"] = json!(v.address);
            out
        }
        M::Poll(p) => match &p.poll {
            enums::Poll::Poll(poll) => json!({
                "type": "poll",
                "question": text(&poll.question),
                "options": poll.answers.iter().filter_map(|a| match a {
                    enums::PollAnswer::PollAnswer(a) => Some(text(&a.text)),
                    _ => None,
                }).collect::<Vec<_>>(),
                "quiz": poll.quiz,
                "multiple_choice": poll.multiple_choice,
                "closed": poll.closed,
            }),
            _ => json!({ "type": "poll" }),
        },
        M::WebPage(w) => match &w.webpage {
            enums::WebPage::WebPage(page) => json!({
                "type": "link_preview",
                "url": page.url,
                "site_name": page.site_name,
                "title": page.title,
                "description": page.description,
            }),
            _ => json!({ "type": "link_preview" }),
        },
        M::Dice(d) => json!({ "type": "dice", "emoji": d.emoticon, "value": d.value }),
        M::Game(_) => json!({ "type": "game" }),
        M::Invoice(_) => json!({ "type": "invoice" }),
        M::Story(_) => json!({ "type": "story" }),
        M::Giveaway(_) | M::GiveawayResults(_) => json!({ "type": "giveaway" }),
        M::PaidMedia(_) => json!({ "type": "paid_media" }),
        M::ToDo(_) => json!({ "type": "checklist" }),
        M::Unsupported => json!({ "type": "unsupported" }),
        _ => json!({ "type": "other" }),
    };
    if let Value::Object(map) = &mut out {
        map.retain(|_, v| !v.is_null());
    }
    out
}

fn geo_record(kind: &str, geo: &enums::GeoPoint) -> Value {
    match geo {
        enums::GeoPoint::GeoPoint(g) => {
            json!({ "type": kind, "latitude": g.lat, "longitude": g.long })
        }
        _ => json!({ "type": kind }),
    }
}

fn photo_record(photo: &types::Photo) -> Value {
    let (w, h) = photo
        .sizes
        .iter()
        .filter_map(|s| match s {
            enums::PhotoSize::PhotoSize(s) => Some((s.w, s.h)),
            enums::PhotoSize::Progressive(s) => Some((s.w, s.h)),
            enums::PhotoSize::PhotoCachedSize(s) => Some((s.w, s.h)),
            _ => None,
        })
        .max_by_key(|&(w, h)| i64::from(w) * i64::from(h))
        .unwrap_or_default();
    json!({
        "type": "photo",
        "id": photo.id,
        "width": w,
        "height": h,
        "date": tg_core::time::isoformat_utc(i64::from(photo.date)),
    })
}

fn document_record(doc: &types::Document) -> Value {
    use enums::DocumentAttribute as A;
    let mut out = Map::new();
    let mut kind = "file";
    for attr in &doc.attributes {
        match attr {
            A::Filename(f) => {
                out.insert("file_name".into(), json!(f.file_name));
            }
            A::Video(v) => {
                kind = if v.round_message {
                    "video_note"
                } else {
                    "video"
                };
                out.insert("duration".into(), json!(v.duration));
                out.insert("width".into(), json!(v.w));
                out.insert("height".into(), json!(v.h));
            }
            A::Audio(a) => {
                kind = if a.voice { "voice" } else { "audio" };
                out.insert("duration".into(), json!(a.duration));
                if let Some(t) = &a.title {
                    out.insert("title".into(), json!(t));
                }
                if let Some(p) = &a.performer {
                    out.insert("performer".into(), json!(p));
                }
            }
            A::ImageSize(i) => {
                out.entry("width").or_insert(json!(i.w));
                out.entry("height").or_insert(json!(i.h));
            }
            A::Sticker(st) => {
                kind = "sticker";
                out.insert("emoji".into(), json!(st.alt));
            }
            A::Animated => kind = "gif",
            A::CustomEmoji(_) => kind = "custom_emoji",
            _ => {}
        }
    }
    let mut record = Map::new();
    record.insert("type".into(), json!(kind));
    record.insert("id".into(), json!(doc.id));
    record.insert("mime_type".into(), json!(doc.mime_type));
    record.insert("size".into(), json!(doc.size));
    record.extend(out);
    record.insert(
        "date".into(),
        json!(tg_core::time::isoformat_utc(i64::from(doc.date))),
    );
    Value::Object(record)
}

fn walk_rich(node: &tl_api::pretty::PrettyValue, out: &mut Vec<(&'static str, i64)>) {
    use tl_api::pretty::PrettyValue;
    match node {
        PrettyValue::List(items) => {
            for item in items {
                walk_rich(item, out);
            }
        }
        PrettyValue::Object { name, fields } => {
            let field = |wanted: &str| {
                fields.iter().find_map(|(k, v)| match v {
                    PrettyValue::Int(id) if *k == wanted => Some(*id),
                    _ => None,
                })
            };
            if *name == "PageBlockDocument" {
                if let Some(id) = field("document_id") {
                    out.push(("documents", id));
                }
            } else {
                for (key, pool) in [
                    ("photo_id", "photos"),
                    ("video_id", "documents"),
                    ("audio_id", "documents"),
                ] {
                    if let Some(id) = field(key) {
                        out.push((pool, id));
                        break;
                    }
                }
            }
            for (_, v) in fields {
                walk_rich(v, out);
            }
        }
        _ => {}
    }
}

fn remote_of(target: &Downloadable) -> Option<(Remote, &'static str, String)> {
    match target {
        Downloadable::Document(d) => Some((
            Remote {
                location: enums::InputFileLocation::InputDocumentFileLocation(Box::new(
                    types::InputDocumentFileLocation {
                        id: d.id,
                        access_hash: d.access_hash,
                        file_reference: d.file_reference.clone(),
                        thumb_size: String::new(),
                    },
                )),
                dc_id: d.dc_id,
                size: Some(d.size),
            },
            "document",
            if d.mime_type == "application/octet-stream" {
                String::new()
            } else {
                guess_extension(&d.mime_type).unwrap_or("").to_owned()
            },
        )),
        Downloadable::Photo(p) => {
            let empty = Vec::new();
            let thumb = pick_thumb(&p.sizes, p.video_sizes.as_ref().unwrap_or(&empty), None)?;
            let (thumb_size, size, ext) = match thumb {
                Thumb::Photo(enums::PhotoSize::PhotoSize(s)) => {
                    (s.r#type.clone(), i64::from(s.size), ".jpg")
                }
                Thumb::Photo(enums::PhotoSize::Progressive(s)) => (
                    s.r#type.clone(),
                    i64::from(s.sizes.iter().copied().max().unwrap_or(0)),
                    ".jpg",
                ),
                Thumb::Video(v) => (v.r#type.clone(), i64::from(v.size), ".mp4"),
                _ => return None,
            };
            Some((
                Remote {
                    location: enums::InputFileLocation::InputPhotoFileLocation(Box::new(
                        types::InputPhotoFileLocation {
                            id: p.id,
                            access_hash: p.access_hash,
                            file_reference: p.file_reference.clone(),
                            thumb_size,
                        },
                    )),
                    dc_id: p.dc_id,
                    size: Some(size),
                },
                "photo",
                ext.to_owned(),
            ))
        }
    }
}

/// The bytes of a cached or stripped photo size, which need no download.
fn cached_photo_bytes(p: &types::Photo) -> Option<Vec<u8>> {
    let empty = Vec::new();
    match pick_thumb(&p.sizes, p.video_sizes.as_ref().unwrap_or(&empty), None)? {
        Thumb::Photo(enums::PhotoSize::PhotoCachedSize(s)) => Some(s.bytes.clone()),
        Thumb::Photo(enums::PhotoSize::PhotoStrippedSize(s)) => Some(stripped_to_jpeg(&s.bytes)),
        _ => None,
    }
}

/// `utils.stripped_photo_to_jpg`.
fn stripped_to_jpeg(stripped: &[u8]) -> Vec<u8> {
    const HEADER: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x28, 0x1c, 0x1e, 0x23, 0x1e,
        0x19, 0x28, 0x23, 0x21, 0x23, 0x2d, 0x2b, 0x28, 0x30, 0x3c, 0x64, 0x41, 0x3c, 0x37, 0x37,
        0x3c, 0x7b, 0x58, 0x5d, 0x49, 0x64, 0x91, 0x80, 0x99, 0x96, 0x8f, 0x80, 0x8c, 0x8a, 0xa0,
        0xb4, 0xe6, 0xc3, 0xa0, 0xaa, 0xda, 0xad, 0x8a, 0x8c, 0xc8, 0xff, 0xcb, 0xda, 0xee, 0xf5,
        0xff, 0xff, 0xff, 0x9b, 0xc1, 0xff, 0xff, 0xff, 0xfa, 0xff, 0xe6, 0xfd, 0xff, 0xf8, 0xff,
        0xdb, 0x00, 0x43, 0x01, 0x2b, 0x2d, 0x2d, 0x3c, 0x35, 0x3c, 0x76, 0x41, 0x41, 0x76, 0xf8,
        0xa5, 0x8c, 0xa5, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8,
        0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8,
        0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8,
        0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x00,
        0x00, 0x00, 0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xff, 0xc4, 0x00,
        0x1f, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b,
        0xff, 0xc4, 0x00, 0xb5, 0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05,
        0x04, 0x04, 0x00, 0x00, 0x01, 0x7d, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21,
        0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08,
        0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a,
        0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37,
        0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56,
        0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
        0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93,
        0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9,
        0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6,
        0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
        0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7,
        0xf8, 0xf9, 0xfa, 0xff, 0xc4, 0x00, 0x1f, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05,
        0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0xff, 0xc4, 0x00, 0xb5, 0x11, 0x00, 0x02, 0x01, 0x02,
        0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77, 0x00, 0x01, 0x02,
        0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22,
        0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15,
        0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
        0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47,
        0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66,
        0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84,
        0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a,
        0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7,
        0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4,
        0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea,
        0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xff, 0xda, 0x00, 0x0c, 0x03, 0x01,
        0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00,
    ];
    if stripped.len() < 3 || stripped.first() != Some(&1) {
        return stripped.to_vec();
    }
    let mut header = HEADER.to_vec();
    if let (Some(h), Some(w)) = (stripped.get(1), stripped.get(2)) {
        if let Some(slot) = header.get_mut(164) {
            *slot = *h;
        }
        if let Some(slot) = header.get_mut(166) {
            *slot = *w;
        }
    }
    let mut out = header;
    out.extend_from_slice(stripped.get(3..).unwrap_or(&[]));
    out.extend_from_slice(&[0xff, 0xd9]);
    out
}

/// Downloads the file into memory: its bytes and file extension; `Ok(None)` when there is
/// nothing to download.
async fn download_bytes(
    client: &TgClient,
    target: &Downloadable,
    limit: Option<u64>,
) -> Result<Option<(Vec<u8>, String)>, DownloadError> {
    if let Downloadable::Photo(p) = target
        && let Some(bytes) = cached_photo_bytes(p)
    {
        return Ok(Some((bytes, ".jpg".to_owned())));
    }
    let Some((remote, _, ext)) = remote_of(target) else {
        return Ok(None);
    };
    let bytes = transfer::download(client, &remote, limit).await?;
    Ok(Some((bytes, ext)))
}

pub(crate) fn message_downloadable(media: &enums::MessageMedia) -> Option<Downloadable> {
    match media {
        enums::MessageMedia::Photo(p) => match &p.photo {
            Some(enums::Photo::Photo(p)) => Some(Downloadable::Photo((**p).clone())),
            _ => None,
        },
        enums::MessageMedia::Document(d) => match &d.document {
            Some(enums::Document::Document(d)) => Some(Downloadable::Document((**d).clone())),
            _ => None,
        },
        enums::MessageMedia::WebPage(w) => match &w.webpage {
            enums::WebPage::WebPage(page) => match (&page.document, &page.photo) {
                (Some(enums::Document::Document(d)), _) => {
                    Some(Downloadable::Document((**d).clone()))
                }
                (_, Some(enums::Photo::Photo(p))) => Some(Downloadable::Photo((**p).clone())),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn media_ttl(media: &enums::MessageMedia) -> i32 {
    match media {
        enums::MessageMedia::Photo(p) => p.ttl_seconds.unwrap_or(0),
        enums::MessageMedia::Document(d) => d.ttl_seconds.unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn entity_noforwards(entity: &Entity) -> bool {
    match entity {
        Entity::Chat(enums::Chat::Chat(c)) => c.noforwards,
        Entity::Chat(enums::Chat::Channel(c)) => c.noforwards,
        _ => false,
    }
}

pub(crate) fn unique_hex() -> String {
    format!(
        "{:016x}{:016x}",
        random_long().cast_unsigned(),
        random_long().cast_unsigned()
    )
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The path with its last suffix replaced (`Path.with_suffix`).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let ext = splitext_ext(&name);
    let stem = name.get(..name.len() - ext.len()).unwrap_or(&name);
    path.with_file_name(format!("{stem}{suffix}"))
}

/// What to do when the file to save already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveMode {
    /// Replace it (`overwrite=true`).
    Overwrite,
    /// Refuse (an explicit `file_path`).
    Refuse,
    /// Save as `name (1).ext`, `name (2).ext`, ... instead (a generated name).
    FreeName,
}

/// Why a file was not saved.
#[derive(Debug)]
enum SaveError {
    /// The target exists and may not be replaced.
    Exists(PathBuf),
    /// Writing failed.
    Io(std::io::Error),
}

/// The most ` (n)` names tried before giving up on a free name.
const MAX_FREE_NAME_TRIES: u32 = 10_000;

/// The reply for a target that exists and may not be replaced.
fn exists_reply(path: &Path) -> String {
    format!(
        "Error: {} already exists. Pass overwrite=true to replace it, or choose another \
         file_path.",
        path.display()
    )
}

/// Writes `bytes` to `path` through a temporary file in the same folder, so a reader never
/// sees a partial file. Without [`SaveMode::Overwrite`] the file is put in place with a hard
/// link, which fails instead of replacing a file that appeared meanwhile. Returns the path the
/// file was saved at.
fn save_file(bytes: &[u8], path: &Path, mode: SaveMode) -> Result<PathBuf, SaveError> {
    let parent = path.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    let staged = parent.join(format!(".telegram-mcp-download-{}", unique_hex()));
    std::fs::write(&staged, bytes).map_err(SaveError::Io)?;
    let placed = place_staged(&staged, path, mode);
    let _ = std::fs::remove_file(&staged);
    placed
}

fn place_staged(staged: &Path, path: &Path, mode: SaveMode) -> Result<PathBuf, SaveError> {
    if mode == SaveMode::Overwrite {
        return std::fs::rename(staged, path)
            .map(|()| path.to_path_buf())
            .map_err(SaveError::Io);
    }
    let mut candidate = path.to_path_buf();
    let mut n = 0;
    loop {
        match link_new(staged, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if mode == SaveMode::Refuse {
                    return Err(SaveError::Exists(candidate));
                }
                n += 1;
                if n > MAX_FREE_NAME_TRIES {
                    return Err(SaveError::Exists(path.to_path_buf()));
                }
                candidate = tg_core::files::numbered_path(path, n);
            }
            Err(e) => return Err(SaveError::Io(e)),
        }
    }
}

/// Puts `staged` at `target` without replacing an existing file: a hard link where the file
/// system has them, else a rename after checking that `target` is free.
fn link_new(staged: &Path, target: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(staged, target) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) if target.exists() => Err(std::io::ErrorKind::AlreadyExists.into()),
        Err(_) => std::fs::rename(staged, target),
    }
}

async fn download_media(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "download_media";
    let app = ctx.state();
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        async move {
            let app = ctx.state();
            let target = match validate_target(
                app,
                Some(&acc),
                TOOL,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Write,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let message_id: i64 = args.get("message_id")?;
            let file_path: Option<String> = args.get("file_path")?;
            let include_metadata: bool = args.get("include_metadata")?;
            let overwrite = args
                .raw("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let media_id = match args.raw("media_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(other) => Some(other.to_string()),
            };
            if app.policy.is_blocked(Some(target.ident()), None) {
                return Ok(privacy_reply(TOOL, BLOCKED_MESSAGE_DATA));
            }
            let outcome = download_media_inner(
                &ctx,
                &acc,
                &target,
                message_id,
                media_id.as_deref(),
                &Output {
                    file_path: file_path.as_deref(),
                    include_metadata,
                    overwrite,
                },
            )
            .await;
            Ok(match outcome {
                Ok(text) => text,
                Err(e) => error_reply(TOOL, &e),
            })
        }
    }))
    .await
}

/// Where and how `download_media` saves the file.
pub(crate) struct Output<'a> {
    pub(crate) file_path: Option<&'a str>,
    pub(crate) include_metadata: bool,
    pub(crate) overwrite: bool,
}

async fn download_media_inner(
    ctx: &ToolContext<App>,
    acc: &Account,
    target: &Target,
    message_id: i64,
    media_id: Option<&str>,
    output: &Output<'_>,
) -> Result<String, ResolveError> {
    const TOOL: &str = "download_media";
    let app = ctx.state();
    let entity = resolve_entity(acc, target).await?;
    if app
        .policy
        .is_blocked(Some(target.ident()), Some(&core_entity(&entity)))
    {
        return Ok(privacy_reply(TOOL, BLOCKED_MESSAGE_DATA));
    }
    if entity_noforwards(&entity) {
        return Ok("Error: Saving media from this Telegram chat is restricted.".into());
    }
    let id = i32::try_from(message_id).unwrap_or(i32::MAX);
    let Some(msg) = get_message(acc, &entity, id).await? else {
        return Ok("Error: No media found in the specified message.".into());
    };
    let Some(m) = msg.as_message() else {
        return Ok("Error: No media found in the specified message.".into());
    };
    let media = m
        .media
        .as_ref()
        .filter(|x| !matches!(x, enums::MessageMedia::Empty));
    if m.noforwards || media.is_some_and(|x| media_ttl(x) > 0) {
        return Ok("Error: Saving this Telegram attachment is restricted.".into());
    }
    let downloadable = if let Some(media) = media {
        if media_id.is_some() {
            return Ok(format!(
                "Error: media_id picks among a rich post's embedded media; message {message_id} \
                 carries regular media — download it without media_id."
            ));
        }
        message_downloadable(media)
    } else {
        let mut pool: Vec<(i64, RichMedia)> = rich_message_media(m)
            .into_iter()
            .filter_map(|(id, media)| media.map(|x| (id, x)))
            .collect();
        if let Some(wanted) = media_id {
            let wanted = tg_core::strconv::strip(wanted);
            pool.retain(|(id, _)| id.to_string() == wanted);
            if pool.is_empty() {
                return Ok(format!(
                    "Error: No rich media with id {wanted} in message {message_id}."
                ));
            }
        }
        let Some((_, first)) = pool.into_iter().next() else {
            return Ok("Error: No media found in the specified message.".into());
        };
        match first {
            RichMedia::Photo(p) => Some(Downloadable::Photo(p)),
            RichMedia::Document(d) => Some(Downloadable::Document(d)),
            RichMedia::Empty => None,
        }
    };
    let default_name = format!(
        "telegram_{target}_{message_id}_{}_{}",
        unix_now(),
        unique_hex()
    );
    let failed = format!("Error: Download failed for message {message_id}.");
    save_download(ctx, acc, downloadable, output, &default_name, &failed, TOOL).await
}

/// Downloads `downloadable` and saves it under the allowed roots with the size limit, path
/// checks and no-overwrite rule of `download_media`; `failed` is the reply when there is
/// nothing to download. Also used by `download_story_media`.
pub(crate) async fn save_download(
    ctx: &ToolContext<App>,
    acc: &Account,
    downloadable: Option<Downloadable>,
    output: &Output<'_>,
    default_name: &str,
    failed: &str,
    tool: &str,
) -> Result<String, ResolveError> {
    let Output {
        file_path,
        include_metadata,
        overwrite,
    } = *output;
    let limit = tg_core::files::max_file_bytes(tool).unwrap_or(u64::MAX);
    let too_large = format!("Error: Media is too large for {tool} (limit: {limit} bytes).");
    if let Some(size) = downloadable.as_ref().and_then(Downloadable::declared_size)
        && u64::try_from(size).unwrap_or(0) > limit
    {
        return Ok(too_large);
    }
    let out_path = match files::writable(ctx, file_path, default_name, tool).await {
        Ok(p) => p,
        Err(text) => return Ok(text),
    };
    let Some(target_media) = downloadable else {
        return Ok(failed.to_owned());
    };
    // The extension is known before downloading, so an existing file is refused without
    // fetching anything.
    let ext = match (remote_of(&target_media), &target_media) {
        (Some((_, _, ext)), _) => ext,
        (None, Downloadable::Photo(_)) => ".jpg".to_owned(),
        (None, _) => return Ok(failed.to_owned()),
    };
    // The output path has no extension yet: add the file's and check the path again.
    let mut final_path = out_path.clone();
    if !ext.is_empty() {
        let with_ext = with_suffix(&out_path, &ext);
        final_path =
            match files::writable(ctx, Some(&with_ext.to_string_lossy()), default_name, tool).await
            {
                Ok(p) => p,
                Err(text) => return Ok(text),
            };
    }
    // An explicit path is never replaced silently; a generated name moves aside instead.
    let explicit = file_path.is_some_and(|p| !tg_core::strconv::strip(p).is_empty());
    let mode = if overwrite {
        SaveMode::Overwrite
    } else if explicit {
        SaveMode::Refuse
    } else {
        SaveMode::FreeName
    };
    if mode == SaveMode::Refuse && final_path.exists() {
        return Ok(exists_reply(&final_path));
    }
    let bytes = match download_bytes(&acc.client, &target_media, Some(limit)).await {
        Ok(Some((bytes, _))) => bytes,
        Ok(None) => return Ok(failed.to_owned()),
        Err(DownloadError::TooLarge) => return Ok(too_large),
        Err(DownloadError::Failed(e)) => return Err(e),
    };
    let size_bytes = bytes.len() as u64;
    if size_bytes > limit {
        return Ok(too_large);
    }
    let mut metadata = None;
    if include_metadata {
        let mut original_filename: Option<String> = None;
        if let Downloadable::Document(d) = &target_media {
            if i64::try_from(size_bytes).unwrap_or(i64::MAX) != d.size {
                return Ok(
                    "Error: Download failed: file size differs from Telegram document metadata."
                        .into(),
                );
            }
            original_filename = d.attributes.iter().find_map(|a| match a {
                enums::DocumentAttribute::Filename(f) => Some(f.file_name.clone()),
                _ => None,
            });
        }
        let mut sha = Sha256::new();
        sha.update(&bytes);
        metadata = Some(json!({
            "path": "",
            "original_filename": original_filename,
            "size_bytes": size_bytes,
            "sha256": sha.hexdigest(),
        }));
    }
    let final_path = match save_file(&bytes, &final_path, mode) {
        Ok(path) => path,
        Err(SaveError::Exists(path)) => return Ok(exists_reply(&path)),
        Err(SaveError::Io(e)) => return Err(local(e.to_string())),
    };
    if let Some(m) = metadata.as_mut().and_then(Value::as_object_mut) {
        m.insert(
            "path".into(),
            Value::String(final_path.display().to_string()),
        );
    }
    let root = crate::media_links::first_server_root();
    let url = crate::media_links::download_url(&final_path, root.as_deref(), None);
    if let Some(mut metadata) = metadata {
        if let (Some(url), Some(m)) = (url, metadata.as_object_mut()) {
            m.insert("download_url".into(), Value::String(url));
        }
        return Ok(dumps(&metadata).unwrap_or_default());
    }
    if let Some(url) = url {
        return Ok(format!(
            "Media downloaded to {}. From another machine, fetch it from {url} (expires in an hour).",
            final_path.display()
        ));
    }
    Ok(format!("Media downloaded to {}.", final_path.display()))
}

// ---------------------------------------------------------------------------------------------
// send_voice / send_sticker / upload_file
// ---------------------------------------------------------------------------------------------

async fn send_voice(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    Box::pin(send_simple_file(ctx, args, "send_voice")).await
}

async fn send_sticker(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    Box::pin(send_simple_file(ctx, args, "send_sticker")).await
}

/// `send_voice` and `send_sticker`: one file, no caption.
async fn send_simple_file(
    ctx: ToolContext<App>,
    args: Args,
    tool: &'static str,
) -> Result<String, ToolError> {
    let app = ctx.state();
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        async move {
            let target = match validate_target(
                ctx.state(),
                Some(&acc),
                tool,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Write,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let file_path: String = args.get("file_path")?;
            let silent: bool = args.get("silent")?;
            let topic_id = opt_i32(&args, "topic_id")?;
            let safe_path = match files::readable(&ctx, &file_path, tool).await {
                Ok(p) => p,
                Err(text) => return Ok(text),
            };
            let voice = tool == "send_voice";
            if voice {
                let shown = safe_path.to_string_lossy().to_lowercase();
                let mime = guess_type(&safe_path.to_string_lossy());
                let lower_ext = splitext_ext(&shown);
                let ok = mime.is_some_and(|m| {
                    m == "audio/ogg" || lower_ext == ".ogg" || lower_ext == ".opus"
                });
                if !ok {
                    return Ok("Error: Voice file must be .ogg or .opus format.".into());
                }
            }
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let peer = input_peer_of(&acc, &entity).await?;
                let (text, entities) =
                    render_caption(&acc.client, "", &CaptionFormat::Default).await?;
                let opts = FileOpts {
                    voice_note: voice,
                    ..FileOpts::default()
                };
                let (media, _) = file_to_media(&acc.client, &safe_path, &opts).await?;
                let send = SendOpts {
                    reply_to: topic_id,
                    silent,
                    schedule: None,
                };
                send_media(&acc.client, &peer, media, text, entities, &send).await
            };
            let shown = safe_path.display();
            Ok(match run.await {
                Ok(ids) if voice => append_ids(
                    format!("Voice message sent to chat {target} from {shown}."),
                    &ids,
                ),
                Ok(_) => format!("Sticker sent to chat {target} from {shown}."),
                Err(e) => error_reply(tool, &e),
            })
        }
    }))
    .await
}

async fn upload_file(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "upload_file";
    let app = ctx.state();
    Box::pin(with_account(app, account_arg(&args), false, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        async move {
            let file_path: String = args.get("file_path")?;
            let safe_path = match files::readable(&ctx, &file_path, TOOL).await {
                Ok(p) => p,
                Err(text) => return Ok(text),
            };
            match transfer::upload_file(&acc.client, &safe_path, None).await {
                Ok(uploaded) => {
                    let payload = json!({
                        "path": safe_path.display().to_string(),
                        "name": uploaded.name,
                        "size": uploaded.size.unwrap_or_else(|| files::file_size(&safe_path)),
                        "md5_checksum": uploaded.md5,
                    });
                    Ok(dumps_indent2(&payload).unwrap_or_default())
                }
                Err(e) => Ok(error_reply(TOOL, &e)),
            }
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// get_media_info / get_sticker_sets
// ---------------------------------------------------------------------------------------------

async fn get_media_info(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_media_info";
    let app = ctx.state();
    Box::pin(with_account(app, account_arg(&args), true, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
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
                Err(text) => return Ok(text),
            };
            let message_id: i64 = args.get("message_id")?;
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let id = i32::try_from(message_id).unwrap_or(i32::MAX);
                let Some(msg) = get_message(&acc, &entity, id).await? else {
                    return Ok("No media found in the specified message.".to_owned());
                };
                let topics = allowed_topics(app, &target, &entity);
                if !in_allowed_topics(&msg, topics.as_ref()) {
                    let topics = topics.unwrap_or_default();
                    let text =
                        topic_outside_message(&target, &topics, &format!("Message {message_id}"));
                    return Ok(privacy_reply(TOOL, &text));
                }
                let Some(m) = msg.as_message() else {
                    return Ok("No media found in the specified message.".to_owned());
                };
                if let Some(media) = &m.media {
                    return Ok(dumps_indent2(&media_record(media)).unwrap_or_default());
                }
                let rich: Vec<Value> = rich_message_media(m)
                    .iter()
                    .filter_map(|(_, x)| x.as_ref().map(RichMedia::record))
                    .collect();
                if rich.is_empty() {
                    return Ok("No media found in the specified message.".to_owned());
                }
                Ok::<_, ResolveError>(dumps_indent2(&rich).unwrap_or_default())
            };
            Ok(match run.await {
                Ok(text) => text,
                Err(e) => error_reply(TOOL, &e),
            })
        }
    }))
    .await
}

async fn get_sticker_sets(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_sticker_sets";
    let app = ctx.state();
    Box::pin(with_account(
        app,
        account_arg(&args),
        true,
        |acc| async move {
            match acc
                .client
                .invoke(&functions::messages::GetAllStickers { hash: 0 })
                .await
            {
                Ok(enums::messages::AllStickers::AllStickers(all)) => {
                    let titles: Vec<String> = all
                        .sets
                        .iter()
                        .filter_map(|s| match s {
                            enums::StickerSet::StickerSet(s) => Some(sanitize_name(&s.title)),
                            _ => None,
                        })
                        .collect();
                    Ok(dumps_indent2(&titles).unwrap_or_default())
                }
                Ok(_) => Ok(error_reply(
                    TOOL,
                    &local("'MessagesAllStickersNotModified' object has no attribute 'sets'"),
                )),
                Err(e) => Ok(error_reply(TOOL, &ResolveError::Rpc(e))),
            }
        },
    ))
    .await
}

// ---------------------------------------------------------------------------------------------
// get_gif_search / send_gif
// ---------------------------------------------------------------------------------------------

type GifKey = (String, i64);

/// GIFs seen by `get_gif_search`, by (account argument, document id).
fn known_gifs() -> &'static Mutex<HashMap<GifKey, enums::InputDocument>> {
    static GIFS: std::sync::OnceLock<Mutex<HashMap<GifKey, enums::InputDocument>>> =
        std::sync::OnceLock::new();
    GIFS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn input_document(d: &enums::Document) -> enums::InputDocument {
    match d {
        enums::Document::Document(d) => {
            enums::InputDocument::InputDocument(Box::new(types::InputDocument {
                id: d.id,
                access_hash: d.access_hash,
                file_reference: d.file_reference.clone(),
            }))
        }
        _ => enums::InputDocument::Empty,
    }
}

fn document_id(d: &enums::Document) -> i64 {
    match d {
        enums::Document::Document(d) => d.id,
        enums::Document::Empty(d) => d.id,
        _ => 0,
    }
}

fn remember_gif(account: &str, d: &enums::Document) -> i64 {
    let id = document_id(d);
    if let Ok(mut map) = known_gifs().lock() {
        map.insert((account.to_owned(), id), input_document(d));
    }
    id
}

async fn get_gif_search(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_gif_search";
    let app = ctx.state();
    let query: String = args.get("query")?;
    let limit: i64 = args.get("limit")?;
    let account = account_arg(&args);
    let given = account.clone();
    let multi = app.accounts.is_multi();
    Box::pin(with_account(app, account, true, |acc| {
        let query = query.clone();
        // A read-only fan-out runs once per account with `account` set to its label.
        let key = given.clone().unwrap_or_else(|| {
            if multi {
                acc.label.clone()
            } else {
                String::new()
            }
        });
        async move {
            let run = async {
                let params = tg_client::IterParams {
                    limit: Some(limit.max(0)),
                    search: Some(&query),
                    filter: Some(enums::MessagesFilter::InputMessagesFilterGif),
                    ..tg_client::IterParams::default()
                };
                let messages = acc
                    .client
                    .iter_messages(None, params)
                    .await?
                    .collect()
                    .await?;
                let mut ids = Vec::new();
                for msg in &messages {
                    if let Some(m) = msg.as_message()
                        && let Some(enums::MessageMedia::Document(d)) = &m.media
                        && let Some(doc) = &d.document
                    {
                        ids.push(remember_gif(&key, doc));
                    }
                }
                Ok::<_, ResolveError>(ids)
            };
            Ok(match run.await {
                Ok(ids) if ids.is_empty() => "[]".to_owned(),
                Ok(ids) => dumps_indent2(&ids).unwrap_or_default(),
                Err(e) => error_reply(TOOL, &e),
            })
        }
    }))
    .await
}

async fn find_gif(
    client: &TgClient,
    key: &str,
    gif_id: i64,
) -> Result<Option<enums::InputDocument>, ResolveError> {
    if let Ok(map) = known_gifs().lock()
        && let Some(found) = map.get(&(key.to_owned(), gif_id))
    {
        return Ok(Some(found.clone()));
    }
    let saved = client
        .invoke(&functions::messages::GetSavedGifs { hash: 0 })
        .await?;
    if let enums::messages::SavedGifs::SavedGifs(saved) = saved {
        for d in &saved.gifs {
            if document_id(d) == gif_id {
                remember_gif(key, d);
                return Ok(Some(input_document(d)));
            }
        }
    }
    Ok(None)
}

async fn send_gif(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "send_gif";
    let app = ctx.state();
    let account = account_arg(&args);
    let key = account.clone().unwrap_or_default();
    Box::pin(with_account(app, account, false, |acc| {
        let ctx = ctx.clone();
        let args = args.clone();
        let key = key.clone();
        async move {
            let target = match validate_target(
                ctx.state(),
                Some(&acc),
                TOOL,
                "chat_id",
                &chat_target_arg(&args),
                PolicyAction::Write,
            )
            .await
            {
                Ok(t) => t,
                Err(text) => return Ok(text),
            };
            let Some(gif_id) = args.raw("gif_id").and_then(Value::as_i64) else {
                return Ok(
                    "Error: gif_id must be a Telegram document ID (integer), not a file path. \
                           Use get_gif_search to find IDs."
                        .into(),
                );
            };
            let silent: bool = args.get("silent")?;
            let topic_id = opt_i32(&args, "topic_id")?;
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let Some(gif) = find_gif(&acc.client, &key, gif_id).await? else {
                    return Ok(None);
                };
                let peer = input_peer_of(&acc, &entity).await?;
                let media = enums::InputMedia::Document(Box::new(types::InputMediaDocument {
                    spoiler: false,
                    id: gif,
                    video_cover: None,
                    video_timestamp: None,
                    ttl_seconds: None,
                    query: None,
                }));
                let send = SendOpts {
                    reply_to: topic_id,
                    silent,
                    schedule: None,
                };
                let ids =
                    send_media(&acc.client, &peer, media, String::new(), Vec::new(), &send).await?;
                Ok::<_, ResolveError>(Some(ids))
            };
            Ok(match run.await {
                Ok(Some(ids)) => append_ids(format!("GIF sent to chat {target}."), &ids),
                Ok(None) => format!(
                    "Error: GIF {gif_id} is unknown to this session. Run get_gif_search first and \
                     use an ID from its result."
                ),
                Err(e) => error_reply(TOOL, &e),
            })
        }
    }))
    .await
}

// ---------------------------------------------------------------------------------------------
// Used by `preview_custom_emoji`
// ---------------------------------------------------------------------------------------------

/// Downloads a custom emoji document into memory: the largest
/// thumbnail when `thumbnail` is set, else the file itself. `Ok(None)` when there is none.
pub(crate) async fn download_document_bytes(
    client: &TgClient,
    doc: &types::Document,
    thumbnail: bool,
) -> Result<Option<Vec<u8>>, ResolveError> {
    if thumbnail {
        let empty = Vec::new();
        let thumbs = doc.thumbs.as_ref().unwrap_or(&empty);
        let thumb = pick_thumb(thumbs, &[], Some(-1));
        let (thumb_size, size) = match thumb {
            Some(Thumb::Photo(enums::PhotoSize::PhotoCachedSize(s))) => {
                return Ok(Some(s.bytes.clone()));
            }
            Some(Thumb::Photo(enums::PhotoSize::PhotoStrippedSize(s))) => {
                return Ok(Some(stripped_to_jpeg(&s.bytes)));
            }
            Some(Thumb::Photo(enums::PhotoSize::PhotoSize(s))) => {
                (s.r#type.clone(), i64::from(s.size))
            }
            Some(Thumb::Photo(enums::PhotoSize::Progressive(s))) => (
                s.r#type.clone(),
                i64::from(s.sizes.iter().copied().max().unwrap_or(0)),
            ),
            _ => return Ok(None),
        };
        let remote = Remote {
            location: enums::InputFileLocation::InputDocumentFileLocation(Box::new(
                types::InputDocumentFileLocation {
                    id: doc.id,
                    access_hash: doc.access_hash,
                    file_reference: doc.file_reference.clone(),
                    thumb_size,
                },
            )),
            dc_id: doc.dc_id,
            size: Some(size),
        };
        return match transfer::download(client, &remote, None).await {
            Ok(b) => Ok(Some(b)),
            Err(DownloadError::Failed(e)) => Err(e),
            Err(DownloadError::TooLarge) => Ok(None),
        };
    }
    match download_bytes(client, &Downloadable::Document(doc.clone()), None).await {
        Ok(x) => Ok(x.map(|(b, _)| b)),
        Err(DownloadError::Failed(e)) => Err(e),
        Err(DownloadError::TooLarge) => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------------
// Used by the story tools
// ---------------------------------------------------------------------------------------------

/// What a file becomes in a story: `photo` for `.jpg`/`.png`, `video` for a video file,
/// `None` for anything else.
pub(crate) fn story_file_kind(path: &Path) -> Option<&'static str> {
    let name = path.to_string_lossy();
    if is_image_name(&name) {
        return Some("photo");
    }
    guess_type(&name)
        .is_some_and(|m| m.starts_with("video/"))
        .then_some("video")
}

/// The upload options of a story file: a video carries its real duration and size, read
/// from the file, and is marked as streamable.
fn story_file_opts(path: &Path) -> FileOpts {
    let mut attributes = Vec::new();
    if let Some(enums::DocumentAttribute::Video(mut v)) = mp4::video_send_attributes(path) {
        v.supports_streaming = true;
        attributes.push(enums::DocumentAttribute::Video(v));
    }
    FileOpts {
        attributes,
        ..FileOpts::default()
    }
}

/// Uploads a story photo or video (see [`story_file_kind`]) with the upload code of
/// `send_file`.
pub(crate) async fn upload_story_media(
    client: &TgClient,
    path: &Path,
) -> Result<enums::InputMedia, ResolveError> {
    let (media, _) = file_to_media(client, path, &story_file_opts(path)).await?;
    Ok(media)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".telegram-mcp-download-"))
            .collect()
    }

    #[test]
    fn an_explicit_path_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        assert_eq!(save_file(b"one", &path, SaveMode::Refuse).unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        match save_file(b"two", &path, SaveMode::Refuse) {
            Err(SaveError::Exists(p)) => assert_eq!(p, path),
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        assert!(exists_reply(&path).contains("overwrite=true"));
        // overwrite=true replaces it.
        assert_eq!(
            save_file(b"three", &path, SaveMode::Overwrite).unwrap(),
            path
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"three");
        assert_eq!(leftovers(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_generated_name_moves_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        std::fs::write(&path, b"old").unwrap();
        std::fs::write(dir.path().join("photo (1).jpg"), b"old 1").unwrap();
        let saved = save_file(b"new", &path, SaveMode::FreeName).unwrap();
        assert_eq!(saved, dir.path().join("photo (2).jpg"));
        assert_eq!(std::fs::read(&saved).unwrap(), b"new");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        let free = save_file(b"x", &dir.path().join("other.png"), SaveMode::FreeName).unwrap();
        assert_eq!(free, dir.path().join("other.png"));
        assert_eq!(leftovers(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn attributes_follow_reference() {
        let (attrs, mime) = get_attributes("/x/clip.mp4", &[], false, false);
        assert_eq!(mime, "video/mp4");
        assert_eq!(attrs.len(), 2);
        let (attrs, mime) = get_attributes("/x/v.ogg", &[], false, true);
        assert_eq!(mime, "audio/ogg");
        assert!(matches!(attrs.get(1), Some(enums::DocumentAttribute::Audio(a)) if a.voice));
        let (attrs, _) = get_attributes("/x/a.bin", &[filename_attribute("b.txt")], false, false);
        assert!(matches!(
            attrs.as_slice(),
            [enums::DocumentAttribute::Filename(f)] if f.file_name == "b.txt"
        ));
        assert!(is_image_name("/a/b.JPG"));
        assert!(!is_image_name("/a/b.webp"));
        assert_eq!(
            with_suffix(Path::new("/a/b"), ".jpg"),
            Path::new("/a/b.jpg")
        );
        assert_eq!(
            append_ids("x".into(), &[Some(1), None]),
            "x\nMessageIDs: [1, null]"
        );
    }

    /// A box: big-endian size, type, payload.
    fn mp4_box(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(payload.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(&kind);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn story_videos_carry_their_duration_and_size() {
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&15_000u32.to_be_bytes());
        let mut tkhd = vec![0u8; 84];
        tkhd[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[76..80].copy_from_slice(&(720u32 << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(1280u32 << 16).to_be_bytes());
        let trak = mp4_box(*b"trak", &mp4_box(*b"tkhd", &tkhd));
        let moov = mp4_box(*b"moov", &[mp4_box(*b"mvhd", &mvhd), trak].concat());
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, [mp4_box(*b"ftyp", b"isom"), moov].concat()).unwrap();
        let opts = story_file_opts(&clip);
        assert!(
            matches!(
                opts.attributes.as_slice(),
                [enums::DocumentAttribute::Video(v)]
                    if (v.duration - 15.0).abs() < f64::EPSILON
                        && (v.w, v.h) == (720, 1280)
                        && v.supports_streaming
            ),
            "{:?}",
            opts.attributes
        );
        assert!(!opts.force_document);
        let photo = dir.path().join("photo.jpg");
        std::fs::write(&photo, b"jpeg").unwrap();
        assert_eq!(story_file_opts(&photo).attributes, Vec::new());
        assert_eq!(story_file_kind(&clip), Some("video"));
        assert_eq!(story_file_kind(&photo), Some("photo"));
    }
}
