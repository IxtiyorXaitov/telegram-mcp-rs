//!
//! Pillow labels each cell with its default font (Aileron at 15 px); here the labels are drawn
//! with a small embedded bitmap font, and the JPEG is written without Pillow's `optimize`
//! pass, so the picture differs from Pillow's pixel for pixel while the layout is the same.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{Rgb, RgbImage};
use tg_client::ResolveError;
use tg_core::policy::PolicyAction;
use tg_mcp::{Args, ToolContext, ToolError, ToolOutput};
use tl_api::{enums, types};

use super::content::{Reply, image_block, text_block, with_account_content};
use super::photos::{PhotoRef, UNKNOWN_SOURCE, list_refs, validate_source};
use super::transfer::{self, DownloadError, Remote, Thumb, pick_thumb};
use super::{Downloadable, chat_target_arg, download_bytes, stripped_to_jpeg};
use crate::app::{App, account_arg, error_reply, resolve_entity, validate_target};
use crate::runtime::TgClient;

const MAXIMUM_TILES: i64 = 12;
const THUMBNAIL_TARGET_PIXELS: i32 = 320;

const CELL_EDGE_PIXELS: u32 = 256;
const LABEL_STRIP_PIXELS: u32 = 26;
const GRID_BACKGROUND: Rgb<u8> = Rgb([24, 24, 24]);
const LABEL_BACKGROUND: Rgb<u8> = Rgb([0, 0, 0]);
const LABEL_FOREGROUND: Rgb<u8> = Rgb([255, 255, 255]);
const MAXIMUM_COLUMNS: usize = 4;
const JPEG_QUALITY: u8 = 88;

/// Label offset inside the strip, as `draw.text((left + 5, strip_top + 5), ...)`.
const LABEL_INSET: u32 = 5;
/// Each font pixel is drawn as a square of this many image pixels.
const GLYPH_SCALE: u32 = 2;
const GLYPH_COLUMNS: u32 = 5;
/// Horizontal distance from one character to the next, in image pixels.
const GLYPH_ADVANCE: u32 = (GLYPH_COLUMNS + 1) * GLYPH_SCALE;

/// A 5x7 bitmap of the characters an identifier can hold; bit 4 is the leftmost column.
fn glyph(c: char) -> Option<[u8; 7]> {
    Some(match c {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        _ => return None,
    })
}

/// `_columns_for(tile_count, requested_columns)`.
fn columns_for(tile_count: usize, requested: Option<i64>) -> usize {
    if let Some(r) = requested.filter(|r| *r > 0) {
        return usize::try_from(r).unwrap_or(usize::MAX).min(tile_count);
    }
    let mut root = 1;
    while root * root < tile_count {
        root += 1;
    }
    MAXIMUM_COLUMNS.min(root.max(1))
}

fn round_half_even(x: f64) -> u32 {
    let r = x.round_ties_even();
    if r <= 0.0 {
        0
    } else if r >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        // In range and integral: checked above.
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let v = r as u32;
        v
    }
}

/// `_fit_within_cell`: scaled (up or down) to fit a cell, Lanczos.
fn fit_within_cell(image: &RgbImage) -> RgbImage {
    let (w, h) = (f64::from(image.width()), f64::from(image.height()));
    let edge = f64::from(CELL_EDGE_PIXELS);
    let scale = (edge / w).min(edge / h);
    let width = round_half_even(w * scale).max(1);
    let height = round_half_even(h * scale).max(1);
    imageops::resize(image, width, height, FilterType::Lanczos3)
}

/// `draw.rectangle([x0, y0, x1, y1])`: both corners inclusive, clipped to the image.
fn fill_rect(sheet: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, colour: Rgb<u8>) {
    let x_end = x1.saturating_add(1).min(sheet.width());
    let y_end = y1.saturating_add(1).min(sheet.height());
    for y in y0..y_end {
        for x in x0..x_end {
            sheet.put_pixel(x, y, colour);
        }
    }
}

fn draw_label(sheet: &mut RgbImage, left: u32, top: u32, label: &str) {
    let mut x0 = left;
    for c in label.chars() {
        if let Some(rows) = glyph(c) {
            for (row, bits) in (0u32..).zip(rows) {
                for col in 0..GLYPH_COLUMNS {
                    if bits & (0x10 >> col) == 0 {
                        continue;
                    }
                    let x = x0 + col * GLYPH_SCALE;
                    let y = top + row * GLYPH_SCALE;
                    fill_rect(
                        sheet,
                        x,
                        y,
                        x + GLYPH_SCALE - 1,
                        y + GLYPH_SCALE - 1,
                        LABEL_FOREGROUND,
                    );
                }
            }
        }
        x0 = x0.saturating_add(GLYPH_ADVANCE);
        if x0 >= sheet.width() {
            break;
        }
    }
}

fn draw_cell(sheet: &mut RgbImage, image_bytes: &[u8], label: &str, left: u32, top: u32) {
    let thumbnail = match image::load_from_memory(image_bytes) {
        Ok(opened) => fit_within_cell(&opened.to_rgb8()),
        Err(_) => RgbImage::from_pixel(CELL_EDGE_PIXELS, CELL_EDGE_PIXELS, GRID_BACKGROUND),
    };
    let centred_left = left + (CELL_EDGE_PIXELS - thumbnail.width().min(CELL_EDGE_PIXELS)) / 2;
    let centred_top = top + (CELL_EDGE_PIXELS - thumbnail.height().min(CELL_EDGE_PIXELS)) / 2;
    imageops::replace(
        sheet,
        &thumbnail,
        i64::from(centred_left),
        i64::from(centred_top),
    );

    let strip_top = top + CELL_EDGE_PIXELS;
    fill_rect(
        sheet,
        left,
        strip_top,
        left + CELL_EDGE_PIXELS,
        strip_top + LABEL_STRIP_PIXELS,
        LABEL_BACKGROUND,
    );
    draw_label(
        sheet,
        left + LABEL_INSET,
        strip_top + LABEL_INSET + 1,
        label,
    );
}

/// `build_contact_sheet(tiles, columns)`: `(image bytes, label)` pairs laid out row-major into
/// one labelled JPEG. `None` for no tiles.
pub(crate) fn build_contact_sheet(
    tiles: &[(Vec<u8>, String)],
    columns: Option<i64>,
) -> Option<Result<Vec<u8>, image::ImageError>> {
    if tiles.is_empty() {
        return None;
    }
    let column_count = columns_for(tiles.len(), columns);
    let row_count = tiles.len().div_ceil(column_count);
    let cell_height = CELL_EDGE_PIXELS + LABEL_STRIP_PIXELS;
    let to_u32 = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let mut sheet = RgbImage::from_pixel(
        to_u32(column_count).saturating_mul(CELL_EDGE_PIXELS),
        to_u32(row_count).saturating_mul(cell_height),
        GRID_BACKGROUND,
    );
    for (position, (bytes, label)) in tiles.iter().enumerate() {
        let left = to_u32(position % column_count) * CELL_EDGE_PIXELS;
        let top = to_u32(position / column_count) * cell_height;
        draw_cell(&mut sheet, bytes, label, left, top);
    }
    let mut rendered = Vec::new();
    let encoded = JpegEncoder::new_with_quality(&mut rendered, JPEG_QUALITY).encode_image(&sheet);
    Some(encoded.map(|()| rendered))
}

/// `_thumbnail_size_index(photo)`: the last size, in the photo's own order, at most 320 wide.
fn thumbnail_size_index(photo: &types::Photo) -> Option<isize> {
    let mut selected = None;
    for (index, size) in photo.sizes.iter().enumerate() {
        let width = match size {
            enums::PhotoSize::PhotoSize(s) => s.w,
            enums::PhotoSize::PhotoCachedSize(s) => s.w,
            enums::PhotoSize::Progressive(s) => s.w,
            _ => 0,
        };
        if 0 < width && width <= THUMBNAIL_TARGET_PIXELS {
            selected = isize::try_from(index).ok();
        }
    }
    selected
}

/// own size-sorted list, which `pick_thumb` reproduces.
async fn download_thumb(
    client: &TgClient,
    photo: &types::Photo,
    index: isize,
) -> Result<Option<Vec<u8>>, ResolveError> {
    let empty = Vec::new();
    let video_sizes = photo.video_sizes.as_ref().unwrap_or(&empty);
    let (thumb_size, size) = match pick_thumb(&photo.sizes, video_sizes, Some(index)) {
        Some(Thumb::Photo(enums::PhotoSize::PhotoCachedSize(s))) => {
            return Ok(Some(s.bytes.clone()));
        }
        Some(Thumb::Photo(enums::PhotoSize::PhotoStrippedSize(s))) => {
            return Ok(Some(stripped_to_jpeg(&s.bytes)));
        }
        Some(Thumb::Photo(enums::PhotoSize::PhotoSize(s))) => (s.r#type.clone(), i64::from(s.size)),
        Some(Thumb::Photo(enums::PhotoSize::Progressive(s))) => (
            s.r#type.clone(),
            i64::from(s.sizes.iter().copied().max().unwrap_or(0)),
        ),
        Some(Thumb::Video(v)) => (v.r#type.clone(), i64::from(v.size)),
        _ => return Ok(None),
    };
    let remote = Remote {
        location: enums::InputFileLocation::InputPhotoFileLocation(Box::new(
            types::InputPhotoFileLocation {
                id: photo.id,
                access_hash: photo.access_hash,
                file_reference: photo.file_reference.clone(),
                thumb_size,
            },
        )),
        dc_id: photo.dc_id,
        size: Some(size),
    };
    match transfer::download(client, &remote, None).await {
        Ok(b) => Ok(Some(b)),
        Err(DownloadError::Failed(e)) => Err(e),
        Err(DownloadError::TooLarge) => Ok(None),
    }
}

/// `download_photo_bytes(client, reference, thumbnail=True)`: the small size when there is
/// one, else the whole photo. Empty when there is nothing to download.
async fn thumbnail_bytes(client: &TgClient, reference: &PhotoRef) -> Result<Vec<u8>, ResolveError> {
    let enums::Photo::Photo(photo) = &reference.photo else {
        return Ok(Vec::new());
    };
    if let Some(index) = thumbnail_size_index(photo)
        && let Some(bytes) = download_thumb(client, photo, index).await?
        && !bytes.is_empty()
    {
        return Ok(bytes);
    }
    match download_bytes(client, &Downloadable::Photo((**photo).clone()), None).await {
        Ok(found) => Ok(found.map_or_else(Vec::new, |(b, _)| b)),
        Err(DownloadError::Failed(e)) => Err(e),
        Err(DownloadError::TooLarge) => Ok(Vec::new()),
    }
}

pub(super) async fn get_photo_sheet(
    ctx: ToolContext<App>,
    args: Args,
) -> Result<ToolOutput, ToolError> {
    const TOOL: &str = "get_photo_sheet";
    let app = ctx.state();
    let source: Option<String> = args.get("source")?;
    let limit: i64 = args.get("limit")?;
    let columns: Option<i64> = args.get("columns")?;
    Box::pin(with_account_content(app, account_arg(&args), |acc| {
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
                Err(text) => return Ok(Reply::Text(text)),
            };
            let Some(source) = validate_source(source.as_deref()) else {
                return Ok(Reply::Text(UNKNOWN_SOURCE.into()));
            };
            let run = async {
                let entity = resolve_entity(&acc, &target).await?;
                let refs = list_refs(&acc, &entity, source, limit.min(MAXIMUM_TILES)).await?;
                if refs.is_empty() {
                    return Ok(Reply::Text(format!(
                        "No {source} photos found for chat {target}."
                    )));
                }
                let mut tiles = Vec::new();
                for reference in &refs {
                    let bytes = thumbnail_bytes(&acc.client, reference).await?;
                    if !bytes.is_empty() {
                        tiles.push((bytes, reference.identifier.to_string()));
                    }
                }
                let Some(sheet) = build_contact_sheet(&tiles, columns) else {
                    return Ok(Reply::Text(format!(
                        "No {source} photos could be downloaded for chat {target}."
                    )));
                };
                let sheet = sheet.map_err(|e| super::local(e.to_string()))?;
                let text = format!(
                    "{} {source} photo(s) for {}, each cell labelled with the id open_photo \
                     accepts.",
                    tiles.len(),
                    entity.marked_id().unwrap_or_default()
                );
                Ok::<_, ResolveError>(Reply::Blocks(vec![
                    text_block(&text),
                    image_block(&sheet, "jpeg"),
                ]))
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

    fn jpeg(w: u32, h: u32, colour: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_pixel(w, h, Rgb(colour));
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&img)
            .unwrap_or_default();
        out
    }

    #[test]
    fn columns_follow_reference() {
        assert_eq!(columns_for(1, None), 1);
        assert_eq!(columns_for(2, None), 2);
        assert_eq!(columns_for(4, None), 2);
        assert_eq!(columns_for(5, None), 3);
        assert_eq!(columns_for(9, None), 3);
        assert_eq!(columns_for(10, None), 4);
        assert_eq!(columns_for(12, None), 4);
        assert_eq!(columns_for(3, Some(5)), 3);
        assert_eq!(columns_for(6, Some(1)), 1);
        assert_eq!(columns_for(6, Some(0)), 3);
        assert_eq!(columns_for(6, Some(-2)), 3);
    }

    #[test]
    fn fit_scales_to_the_long_side() {
        let img = RgbImage::new(320, 160);
        let fitted = fit_within_cell(&img);
        assert_eq!((fitted.width(), fitted.height()), (256, 128));
        let small = RgbImage::new(100, 50);
        let fitted = fit_within_cell(&small);
        assert_eq!((fitted.width(), fitted.height()), (256, 128));
    }

    #[test]
    fn sheet_has_the_grid_size() {
        let tiles: Vec<(Vec<u8>, String)> = (0..5)
            .map(|i| (jpeg(320, 240, [200, 10, 10]), format!("{}", 1000 + i)))
            .chain(std::iter::once((b"not an image".to_vec(), "-7".to_owned())))
            .collect();
        let Some(Ok(bytes)) = build_contact_sheet(&tiles, None) else {
            panic!("no sheet");
        };
        let decoded =
            image::load_from_memory(&bytes).map_or_else(|_| RgbImage::new(0, 0), |i| i.to_rgb8());
        assert_eq!((decoded.width(), decoded.height()), (3 * 256, 2 * 282));
        // A label strip is black, the letterbox is the grid colour.
        let strip = decoded.get_pixel(250, 256 + 24);
        assert!(strip.0.iter().all(|c| *c < 16));
        let letterbox = decoded.get_pixel(128, 5);
        assert!(letterbox.0.iter().all(|c| (10..40).contains(c)));
        assert!(build_contact_sheet(&[], None).is_none());
    }

    #[test]
    fn rounding_is_half_even() {
        assert_eq!(round_half_even(2.5), 2);
        assert_eq!(round_half_even(3.5), 4);
        assert_eq!(round_half_even(127.4), 127);
    }
}
