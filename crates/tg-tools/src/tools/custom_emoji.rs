//! Custom emoji tools: list the installed packs, show one pack, and preview an emoji.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use tg_client::ResolveError;
use tg_core::json::dumps_indent2;
use tg_core::sanitize::{sanitize, sanitize_name};
use tg_core::strconv;
use tg_core::time::isoformat_utc;
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolOutput, ToolRegistry};
use tl_api::{enums, functions, types};

use crate::app::{App, account_arg, error_reply, with_account};
use crate::tools::media::content::{Reply, image_block, text_block, with_account_content};
use crate::tools::media::{download_document_bytes, files};

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_custom_emoji_packs", get_custom_emoji_packs)?;
    reg.register("get_custom_emoji_pack", get_custom_emoji_pack)?;
    reg.register("preview_custom_emoji", preview_custom_emoji)?;
    Ok(())
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The run of `[a-zA-Z0-9_]` at the start of `s`.
fn word_prefix(s: &str) -> &str {
    let end = s.bytes().position(|b| !is_word_byte(b)).unwrap_or(s.len());
    s.get(..end).unwrap_or("")
}

/// The `[a-zA-Z0-9_]+` run right after the leftmost occurrence of any prefix.
fn search_after<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for (i, _) in s.char_indices() {
        let rest = s.get(i..).unwrap_or("");
        for prefix in prefixes {
            if let Some(after) = rest.strip_prefix(prefix) {
                let word = word_prefix(after);
                if !word.is_empty() {
                    return Some(word);
                }
            }
        }
    }
    None
}

/// The short name of an emoji pack from an `addemoji/` or `addstickers/` link, a `set=`
/// parameter, a bare short name, or the last path segment (non-word characters dropped).
#[must_use]
pub fn extract_pack_short_name(pack: &str) -> String {
    if pack.is_empty() {
        return String::new();
    }
    let s = strconv::strip(pack);
    if let Some(name) = search_after(s, &["addemoji/", "addstickers/"]) {
        return name.to_owned();
    }
    if let Some(name) = search_after(s, &["set="]) {
        return name.to_owned();
    }
    if !s.is_empty() && s.bytes().all(is_word_byte) {
        return s.to_owned();
    }
    let last = s.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    last.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

fn pack_entry(s: &types::StickerSet) -> Value {
    let mut pack = Map::new();
    pack.insert("id".into(), Value::String(s.id.to_string()));
    pack.insert("title".into(), Value::String(sanitize_name(&s.title)));
    pack.insert("short_name".into(), Value::String(s.short_name.clone()));
    pack.insert("count".into(), json!(s.count));
    pack.insert("archived".into(), Value::Bool(s.archived));
    pack.insert("official".into(), Value::Bool(s.official));
    pack.insert("masks".into(), Value::Bool(s.masks));
    pack.insert("emojis".into(), Value::Bool(s.emojis));
    pack.insert(
        "url".into(),
        if s.short_name.is_empty() {
            Value::Null
        } else {
            Value::String(format!("https://t.me/addemoji/{}", s.short_name))
        },
    );
    if let Some(date) = s.installed_date.filter(|d| *d != 0) {
        pack.insert(
            "installed_date".into(),
            Value::String(isoformat_utc(i64::from(date))),
        );
    }
    Value::Object(pack)
}

fn covered_set(c: &enums::StickerSetCovered) -> Option<&enums::StickerSet> {
    match c {
        enums::StickerSetCovered::StickerSetCovered(c) => Some(&c.set),
        enums::StickerSetCovered::StickerSetMultiCovered(c) => Some(&c.set),
        enums::StickerSetCovered::StickerSetFullCovered(c) => Some(&c.set),
        enums::StickerSetCovered::StickerSetNoCovered(c) => Some(&c.set),
        _ => None,
    }
}

async fn get_custom_emoji_packs(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_custom_emoji_packs";
    let app = ctx.state();
    let query: Option<String> = args.get("query")?;
    let featured: bool = args.get("featured")?;
    let limit: i64 = args.get("limit")?;
    with_account(app, account_arg(&args), true, |acc| {
        let query = query.clone();
        async move {
            let c = &acc.client;
            let q = query.as_deref().map_or("", strconv::strip);
            let sets: Result<Vec<enums::StickerSet>, tg_client::Error> = if !q.is_empty() {
                c.invoke(&functions::messages::SearchEmojiStickerSets {
                    exclude_featured: false,
                    q: q.to_owned(),
                    hash: 0,
                })
                .await
                .map(|r| match r {
                    enums::messages::FoundStickerSets::FoundStickerSets(f) => f
                        .sets
                        .iter()
                        .filter_map(|s| covered_set(s).cloned())
                        .collect(),
                    _ => Vec::new(),
                })
            } else if featured {
                c.invoke(&functions::messages::GetFeaturedEmojiStickers { hash: 0 })
                    .await
                    .map(|r| match r {
                        enums::messages::FeaturedStickers::FeaturedStickers(f) => f
                            .sets
                            .iter()
                            .filter_map(|s| covered_set(s).cloned())
                            .collect(),
                        _ => Vec::new(),
                    })
            } else {
                c.invoke(&functions::messages::GetEmojiStickers { hash: 0 })
                    .await
                    .map(|r| match r {
                        enums::messages::AllStickers::AllStickers(a) => a.sets,
                        _ => Vec::new(),
                    })
            };
            let sets = match sets {
                Ok(s) => s,
                Err(e) => return Ok(error_reply(TOOL, &ResolveError::Rpc(e))),
            };
            let mut packs = Vec::new();
            for set in &sets {
                let enums::StickerSet::StickerSet(s) = set else {
                    continue;
                };
                packs.push(pack_entry(s));
                if i64::try_from(packs.len()).unwrap_or(i64::MAX) >= limit {
                    break;
                }
            }
            Ok(dumps_indent2(&packs).unwrap_or_default())
        }
    })
    .await
}

fn document_attributes(doc: &enums::Document) -> &[enums::DocumentAttribute] {
    match doc {
        enums::Document::Document(d) => &d.attributes,
        _ => &[],
    }
}

fn emoji_entry(doc: &enums::Document, doc_to_emoticon: &HashMap<i64, String>) -> Value {
    let (doc_id, mime_type) = match doc {
        enums::Document::Document(d) => (d.id, d.mime_type.as_str()),
        enums::Document::Empty(d) => (d.id, ""),
        _ => (0, ""),
    };
    let mut alt = doc_to_emoticon.get(&doc_id).cloned().unwrap_or_default();
    let mut free = false;
    let attributes = document_attributes(doc);
    for attr in attributes {
        match attr {
            enums::DocumentAttribute::CustomEmoji(a) => {
                if !a.alt.is_empty() {
                    alt.clone_from(&a.alt);
                }
                free = a.free;
            }
            enums::DocumentAttribute::Sticker(a) if !a.alt.is_empty() => {
                alt.clone_from(&a.alt);
            }
            _ => {}
        }
    }
    let is_animated = mime_type == "application/x-tgsticker"
        || attributes
            .iter()
            .any(|a| matches!(a, enums::DocumentAttribute::Animated));
    let is_video = mime_type == "video/webm"
        || attributes
            .iter()
            .any(|a| matches!(a, enums::DocumentAttribute::Video(_)));
    let fmt = if is_animated {
        "animated"
    } else if is_video {
        "video"
    } else {
        "static"
    };
    let shown = sanitize(&alt);
    json!({
        "document_id": doc_id.to_string(),
        "id": doc_id.to_string(),
        "alt": shown,
        "emoji": shown,
        "free": free,
        "format": fmt,
        "mime_type": mime_type,
    })
}

fn pack_json(set: &types::messages::StickerSet) -> Option<String> {
    let enums::StickerSet::StickerSet(meta) = &set.set else {
        return None;
    };
    let is_emoji = meta.emojis;
    let url_prefix = if is_emoji { "addemoji" } else { "addstickers" };
    let pack_info = json!({
        "id": meta.id.to_string(),
        "title": sanitize_name(&meta.title),
        "short_name": meta.short_name,
        "count": meta.count,
        "is_emoji": is_emoji,
        "archived": meta.archived,
        "official": meta.official,
        "url": if meta.short_name.is_empty() {
            Value::Null
        } else {
            Value::String(format!("https://t.me/{url_prefix}/{}", meta.short_name))
        },
    });
    let mut doc_to_emoticon: HashMap<i64, String> = HashMap::new();
    for pack in &set.packs {
        let enums::StickerPack::StickerPack(p) = pack else {
            continue;
        };
        for doc_id in &p.documents {
            doc_to_emoticon
                .entry(*doc_id)
                .or_insert_with(|| p.emoticon.clone());
        }
    }
    let emojis: Vec<Value> = set
        .documents
        .iter()
        .map(|d| emoji_entry(d, &doc_to_emoticon))
        .collect();
    Some(dumps_indent2(&json!({"pack": pack_info, "emojis": emojis})).unwrap_or_default())
}

async fn get_custom_emoji_pack(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_custom_emoji_pack";
    let app = ctx.state();
    let pack: String = args.get("pack")?;
    let short_name = extract_pack_short_name(&pack);
    with_account(app, account_arg(&args), true, |acc| {
        let short_name = short_name.clone();
        async move {
            if short_name.is_empty() {
                return Ok("Error: Invalid pack name or URL provided.".to_owned());
            }
            let req = functions::messages::GetStickerSet {
                stickerset: enums::InputStickerSet::ShortName(Box::new(
                    types::InputStickerSetShortName {
                        short_name: short_name.clone(),
                    },
                )),
                hash: 0,
            };
            let result = match acc.client.invoke(&req).await {
                Ok(r) => r,
                Err(tg_client::Error::Rpc(rpc)) if rpc.message == "STICKERSET_INVALID" => {
                    return Ok(format!(
                        "Error: Emoji pack '{short_name}' not found or is invalid."
                    ));
                }
                Err(e) => return Ok(error_reply(TOOL, &ResolveError::Rpc(e))),
            };
            let json = match result {
                enums::messages::StickerSet::StickerSet(set) => pack_json(&set),
                _ => None,
            };
            Ok(json.unwrap_or_else(|| format!("Emoji pack '{short_name}' has no set metadata.")))
        }
    })
    .await
}

/// The extension and image format of downloaded emoji bytes.
fn sniff(data: &[u8]) -> (&'static str, Option<&'static str>) {
    if data.starts_with(b"\xff\xd8\xff") {
        (".jpg", Some("jpeg"))
    } else if data.starts_with(b"\x89PNG") {
        (".png", Some("png"))
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP".as_slice()) {
        (".webp", Some("webp"))
    } else if data.starts_with(b"\x1f\x8b") {
        (".tgs", None)
    } else if data.starts_with(b"\x1aE\xdf\xa3") {
        (".webm", None)
    } else {
        (".webp", None)
    }
}

/// A positive document id from a string or number argument; anything else is `None`.
fn positive_id(value: Option<&Value>) -> Option<i64> {
    let text = match value? {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    match strconv::parse_int(strconv::strip(&text))? {
        strconv::WideInt::Small(v) if v > 0 => Some(v),
        _ => None,
    }
}

async fn preview_custom_emoji(ctx: ToolContext<App>, args: Args) -> Result<ToolOutput, ToolError> {
    const TOOL: &str = "preview_custom_emoji";
    let app = ctx.state();
    let thumbnail: bool = args.get("thumbnail")?;
    let save_path: Option<String> = args.get("save_path")?;
    let doc_id = positive_id(args.raw("document_id"));
    Box::pin(with_account_content(app, account_arg(&args), |acc| {
        let ctx = ctx.clone();
        let save_path = save_path.clone();
        async move {
            let Some(doc_id) = doc_id else {
                return Ok(Reply::Text(
                    "Error: Invalid document_id: must be a positive integer.".into(),
                ));
            };
            let run = async {
                let docs = acc
                    .client
                    .invoke(&functions::messages::GetCustomEmojiDocuments {
                        document_id: vec![doc_id],
                    })
                    .await?;
                let Some(doc) = docs.into_iter().next() else {
                    return Ok(Reply::Text(format!(
                        "Error: Custom emoji with document ID {doc_id} not found."
                    )));
                };
                let enums::Document::Document(doc) = doc else {
                    return Ok(Reply::Text(format!(
                        "Error: Failed to download media for custom emoji {doc_id}."
                    )));
                };
                let mut data = None;
                if thumbnail {
                    data = download_document_bytes(&acc.client, &doc, true)
                        .await
                        .ok()
                        .flatten();
                }
                if data.as_ref().is_none_or(Vec::is_empty) {
                    data = download_document_bytes(&acc.client, &doc, false).await?;
                }
                let Some(data) = data.filter(|d| !d.is_empty()) else {
                    return Ok(Reply::Text(format!(
                        "Error: Failed to download media for custom emoji {doc_id}."
                    )));
                };
                let (ext, img_format) = sniff(&data);
                let mut saved = None;
                if let Some(raw) = save_path.as_deref().filter(|p| !p.is_empty()) {
                    let default = format!("custom_emoji_{doc_id}{ext}");
                    let kept = match files::writable(&ctx, Some(raw), &default, TOOL).await {
                        Ok(p) => p,
                        Err(text) => return Ok(Reply::Text(text)),
                    };
                    if let Some(parent) = kept.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| ResolveError::NotFound(e.to_string()))?;
                    }
                    std::fs::write(&kept, &data)
                        .map_err(|e| ResolveError::NotFound(e.to_string()))?;
                    saved = Some(kept.display().to_string());
                }
                if let Some(fmt) = img_format {
                    let image = image_block(&data, fmt);
                    return Ok(Reply::Blocks(match saved {
                        Some(path) => vec![
                            text_block(&format!("Custom emoji {doc_id} saved to {path}.")),
                            image,
                        ],
                        None => vec![image],
                    }));
                }
                if let Some(path) = saved {
                    return Ok(Reply::Text(format!(
                        "Custom emoji {doc_id} downloaded and saved to {path}."
                    )));
                }
                Ok::<_, ResolveError>(Reply::Text(format!(
                    "Error: Custom emoji {doc_id} has format '{}' ({}) which cannot be rendered as \
                     a static image without thumbnail. Please call with thumbnail=True or provide \
                     save_path to download.",
                    ext.trim_start_matches('.'),
                    doc.mime_type
                )))
            };
            Ok(match run.await {
                Ok(reply) => reply,
                Err(e) => Reply::Text(error_reply(TOOL, &e)),
            })
        }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names() {
        assert_eq!(
            extract_pack_short_name("https://t.me/addemoji/AnimatedDogs"),
            "AnimatedDogs"
        );
        assert_eq!(
            extract_pack_short_name("t.me/addstickers/Cats_1/"),
            "Cats_1"
        );
        assert_eq!(extract_pack_short_name("tg://addemoji?set=Abc"), "Abc");
        assert_eq!(extract_pack_short_name("  Plain_1 "), "Plain_1");
        assert_eq!(extract_pack_short_name("https://x.y/a-b.c/"), "abc");
        assert_eq!(extract_pack_short_name("addemoji/"), "addemoji");
        assert_eq!(extract_pack_short_name(""), "");
    }
}
