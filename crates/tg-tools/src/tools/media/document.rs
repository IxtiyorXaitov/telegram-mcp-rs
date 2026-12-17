//! `inspect_document` and `prepare_upload`.

use tg_client::ResolveError;
use tg_core::policy::{PolicyAction, topic_outside_message};
use tg_mcp::{Args, ToolContext, ToolError, ToolOutput};
use tl_api::{enums, types};

use super::content::{Reply, image_block, with_account_content};
use super::{
    DownloadError, allowed_topics, chat_target_arg, download_bytes, get_message, in_allowed_topics,
    local, message_downloadable, privacy_reply,
};
use crate::app::{
    App, account_arg, error_reply, error_reply_with, resolve_entity, validate_target,
};
use crate::media_links;

const INSPECT_IMAGE_EXTENSIONS: &[&str] = &[".jpg", ".jpeg", ".png", ".webp", ".gif"];
const INSPECT_TEXT_EXTENSIONS: &[&str] = &[
    ".txt", ".csv", ".json", ".md", ".log", ".yaml", ".yml", ".xml", ".html",
];

/// Image format from the file signature, limited to the image types clients accept.
fn sniff_image_format(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if data.starts_with(b"\xff\xd8\xff") {
        return Some("jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if data.get(..4) == Some(b"RIFF".as_slice()) && data.get(8..12) == Some(b"WEBP".as_slice()) {
        return Some("webp");
    }
    None
}

/// The web page of a link preview.
fn web_preview(media: &enums::MessageMedia) -> Option<&types::WebPage> {
    match media {
        enums::MessageMedia::WebPage(w) => match &w.webpage {
            enums::WebPage::WebPage(page) => Some(page),
            _ => None,
        },
        _ => None,
    }
}

/// The file name and MIME type of the message's photo or document (also inside a link
/// preview); both empty for other media.
fn file_name_and_mime(media: &enums::MessageMedia) -> (String, String) {
    let photo = match media {
        enums::MessageMedia::Photo(p) => matches!(p.photo, Some(enums::Photo::Photo(_))),
        _ => web_preview(media).is_some_and(|w| matches!(w.photo, Some(enums::Photo::Photo(_)))),
    };
    if photo {
        return (String::new(), "image/jpeg".to_owned());
    }
    let document = match media {
        enums::MessageMedia::Document(d) => match &d.document {
            Some(enums::Document::Document(d)) => Some(&**d),
            _ => None,
        },
        _ => web_preview(media).and_then(|w| match &w.document {
            Some(enums::Document::Document(d)) => Some(&**d),
            _ => None,
        }),
    };
    let Some(doc) = document else {
        return (String::new(), String::new());
    };
    let name = doc
        .attributes
        .iter()
        .find_map(|a| match a {
            enums::DocumentAttribute::Filename(f) => Some(f.file_name.clone()),
            _ => None,
        })
        .unwrap_or_default();
    (name, doc.mime_type.clone())
}

/// `Path(filename).suffix.lower()`.
fn lower_suffix(filename: &str) -> String {
    let name = tg_core::files::path_name(filename);
    tg_core::strconv::lower(tg_core::files::path_suffix(name))
}

/// The bytes as UTF-8, falling back to Latin-1.
fn decode_text(data: Vec<u8>) -> String {
    match String::from_utf8(data) {
        Ok(s) => s,
        Err(e) => e.into_bytes().iter().map(|&b| char::from(b)).collect(),
    }
}

/// The text of each page of a PDF.
///
/// A page whose content cannot be interpreted yields no text; a document that cannot be
/// loaded or decrypted with the empty password is an error.
fn pdf_page_texts(data: &[u8]) -> Result<Vec<String>, String> {
    let mut doc = pdf_extract::Document::load_mem(data).map_err(|e| format!("{e:?}"))?;
    if doc.is_encrypted() {
        doc.decrypt("").map_err(|e| format!("{e:?}"))?;
    }
    let pages = doc.get_pages();
    let mut texts = Vec::with_capacity(pages.len());
    for &number in pages.keys() {
        let mut text = String::new();
        let done = {
            let mut output = pdf_extract::PlainTextOutput::new(&mut text);
            pdf_extract::output_doc_page(&doc, &mut output, number)
        };
        if done.is_err() {
            text.clear();
        }
        texts.push(single_line_breaks(&text));
    }
    Ok(texts)
}

/// Runs of line breaks collapsed into one: the extractor marks wide vertical gaps with a blank
/// line, which is not wanted in the page text.
fn single_line_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\n' && out.ends_with('\n') {
            continue;
        }
        out.push(c);
    }
    out
}

/// The reply for a PDF's page texts.
fn pdf_reply(filename: &str, page_texts: &[String]) -> String {
    let mut has_any_text = false;
    let mut pages = Vec::with_capacity(page_texts.len());
    for (i, raw) in page_texts.iter().enumerate() {
        let extracted = tg_core::strconv::strip(raw);
        if !extracted.is_empty() {
            has_any_text = true;
        }
        pages.push(format!("--- Page {} ---\n{extracted}", i + 1));
    }
    let count = page_texts.len();
    if !has_any_text {
        return format!(
            "Error: Document '{filename}' ({count} pages) does not contain a text layer \
             (possibly a scanned image without OCR)."
        );
    }
    let joined = pages.join("\n\n");
    let full_text = tg_core::strconv::strip(&joined);
    format!("Contents of document '{filename}' ({count} pages):\n\n{full_text}")
}

fn unsupported(filename: &str, mime_type: &str) -> String {
    format!(
        "Error: File format '{filename}' ({mime_type}) is not currently supported for direct text \
         analysis."
    )
}

pub(super) async fn inspect_document(
    ctx: ToolContext<App>,
    args: Args,
) -> Result<ToolOutput, ToolError> {
    const TOOL: &str = "inspect_document";
    let app = ctx.state();
    let message_id: i64 = args.get("message_id")?;
    let message_id = i32::try_from(message_id).unwrap_or(i32::MAX);
    Box::pin(with_account_content(app, account_arg(&args), |acc| {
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
                Err(text) => return Ok(Reply::Text(text)),
            };
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let msg = get_message(&acc, &entity, message_id).await?;
                let topics = allowed_topics(app, &target, &entity);
                if let Some(m) = &msg
                    && let Some(topics) = topics.as_ref()
                    && !in_allowed_topics(m, Some(topics))
                {
                    let text =
                        topic_outside_message(&target, topics, &format!("Message {message_id}"));
                    return Ok(Reply::Text(privacy_reply(TOOL, &text)));
                }
                let media = msg
                    .as_ref()
                    .and_then(|m| m.as_message())
                    .and_then(|m| m.media.as_ref())
                    .filter(|m| !matches!(m, enums::MessageMedia::Empty));
                let Some(media) = media else {
                    return Ok(Reply::Text(
                        "Error: There is no attached document or media file in the specified \
                         message."
                            .to_owned(),
                    ));
                };
                let (filename, mime_type) = file_name_and_mime(media);
                let ext = lower_suffix(&filename);
                let is_image = mime_type.starts_with("image/")
                    || INSPECT_IMAGE_EXTENSIONS.contains(&ext.as_str());
                let is_pdf = mime_type == "application/pdf" || ext == ".pdf";
                let is_text = mime_type.starts_with("text/")
                    || INSPECT_TEXT_EXTENSIONS.contains(&ext.as_str());
                if !(is_image || is_pdf || is_text) {
                    // Nothing below can read it, so do not download it just to say so.
                    return Ok(Reply::Text(unsupported(&filename, &mime_type)));
                }
                let downloaded = match message_downloadable(media) {
                    Some(target) => match download_bytes(&acc.client, &target, None).await {
                        Ok(found) => found.map(|(bytes, _)| bytes),
                        Err(DownloadError::TooLarge) => None,
                        Err(DownloadError::Failed(e)) => return Err(e),
                    },
                    None => None,
                };
                let Some(data) = downloaded.filter(|d| !d.is_empty()) else {
                    return Ok(Reply::Text(
                        "Error: Failed to read the contents of the document.".to_owned(),
                    ));
                };
                if is_image {
                    // The declared type and the extension are not trustworthy (a GIF sent as
                    // "smile.jpg", HEIC, BMP ...), and a wrong media type makes the client
                    // reject the image: name the format from the bytes.
                    let Some(format) = sniff_image_format(&data) else {
                        return Ok(Reply::Text(format!(
                            "Error: Image '{filename}' ({mime_type}) is not in a viewable image \
                             format; supported formats are JPEG, PNG, GIF and WebP."
                        )));
                    };
                    return Ok(Reply::Blocks(vec![image_block(&data, format)]));
                }
                if is_pdf {
                    // The PDF parser may panic on malformed input; a blocking task turns that
                    // into a join error.
                    let parsed = tokio::task::spawn_blocking(move || pdf_page_texts(&data))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                    return Ok(Reply::Text(match parsed {
                        Ok(pages) => pdf_reply(&filename, &pages),
                        Err(err) => error_reply_with(TOOL, &local(err), "Error reading PDF."),
                    }));
                }
                Ok::<_, ResolveError>(Reply::Text(decode_text(data)))
            };
            Ok(match run.await {
                Ok(reply) => reply,
                Err(e) => Reply::Text(error_reply(TOOL, &e)),
            })
        }
    }))
    .await
}

pub(super) async fn prepare_upload(
    _ctx: ToolContext<App>,
    args: Args,
) -> Result<String, ToolError> {
    let filename: String = args.get("filename")?;
    let root = media_links::first_server_root();
    let Some(slot) = media_links::upload_slot(&filename, root.as_deref(), None) else {
        return Ok(
            "Error: prepare_upload needs TELEGRAM_MEDIA_BASE_URL, a server allowed root \
                   (TELEGRAM_ALLOWED_ROOTS) and a non-empty filename."
                .to_owned(),
        );
    };
    Ok(tg_core::json::dumps_value(&serde_json::json!({
        "url": slot.url,
        "file_path": slot.file_path,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_formats_come_from_the_bytes() {
        assert_eq!(sniff_image_format(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
        assert_eq!(sniff_image_format(b"\xff\xd8\xff\xe0"), Some("jpeg"));
        assert_eq!(sniff_image_format(b"GIF89a.."), Some("gif"));
        assert_eq!(sniff_image_format(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(sniff_image_format(b"BM...."), None);
        assert_eq!(sniff_image_format(b"RIFF"), None);
    }

    #[test]
    fn suffix_follows_pathlib() {
        assert_eq!(lower_suffix("Report.PDF"), ".pdf");
        assert_eq!(lower_suffix(".bashrc"), "");
        assert_eq!(lower_suffix("a/b.tar.GZ"), ".gz");
        assert_eq!(lower_suffix(""), "");
    }

    #[test]
    fn text_falls_back_to_latin1() {
        assert_eq!(decode_text(b"caf\xc3\xa9".to_vec()), "café");
        assert_eq!(decode_text(b"caf\xe9".to_vec()), "café");
    }

    #[test]
    fn pdf_reply_texts() {
        let empty = vec![" \n".to_owned(), String::new()];
        assert_eq!(
            pdf_reply("scan.pdf", &empty),
            "Error: Document 'scan.pdf' (2 pages) does not contain a text layer (possibly a \
             scanned image without OCR)."
        );
        let pages = vec!["\nHello\n".to_owned(), String::new(), "World ".to_owned()];
        assert_eq!(
            pdf_reply("a.pdf", &pages),
            "Contents of document 'a.pdf' (3 pages):\n\n--- Page 1 ---\nHello\n\n--- Page 2 \
             ---\n\n\n--- Page 3 ---\nWorld"
        );
    }

    #[test]
    fn broken_pdf_is_an_error() {
        assert!(pdf_page_texts(b"not a pdf").is_err());
    }

    #[test]
    fn blank_lines_collapse() {
        assert_eq!(single_line_breaks("\n\nA\nB\n\n\nC"), "\nA\nB\nC");
    }
}
