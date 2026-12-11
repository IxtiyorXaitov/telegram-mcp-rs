//! Duration and display size of an MP4/MOV file (`_mp4_video_attributes`), so videos are not
//! sent as 1x1 and 0:00.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use tl_api::{enums, types};

use super::util::guess_type;

fn read_at(f: &mut File, offset: u64, len: u64) -> Option<Vec<u8>> {
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = Vec::new();
    f.take(len).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    let b: [u8; 4] = data.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(b))
}

fn be64(data: &[u8], at: usize) -> Option<u64> {
    let b: [u8; 8] = data.get(at..at + 8)?.try_into().ok()?;
    Some(u64::from_be_bytes(b))
}

/// `(payload_start, payload_end)` of the first child box named `wanted`.
fn find_box(f: &mut File, start: u64, end: u64, wanted: [u8; 4]) -> Option<(u64, u64)> {
    let mut offset = start;
    while offset + 8 <= end {
        let header = read_at(f, offset, 8)?;
        if header.len() < 8 {
            return None;
        }
        let mut size = u64::from(be32(&header, 0)?);
        let box_type = header.get(4..8)?;
        let mut payload_start = offset + 8;
        if size == 1 {
            let large = read_at(f, offset + 8, 8)?;
            if large.len() < 8 {
                return None;
            }
            size = be64(&large, 0)?;
            payload_start = offset + 16;
        } else if size == 0 {
            size = end - offset;
        }
        if size < payload_start - offset {
            return None;
        }
        if box_type == wanted.as_slice() {
            return Some((payload_start, offset.saturating_add(size).min(end)));
        }
        offset = offset.saturating_add(size);
    }
    None
}

fn parse_mvhd(f: &mut File, start: u64, end: u64) -> Option<(u64, u64)> {
    let data = read_at(f, start, 32.min(end.saturating_sub(start)))?;
    if data.first() == Some(&1) {
        if data.len() < 32 {
            return None;
        }
        Some((u64::from(be32(&data, 20)?), be64(&data, 24)?))
    } else {
        if data.len() < 20 {
            return None;
        }
        Some((u64::from(be32(&data, 12)?), u64::from(be32(&data, 16)?)))
    }
}

fn parse_tkhd(f: &mut File, start: u64, end: u64) -> Option<(i32, i32)> {
    let data = read_at(f, start, 96.min(end.saturating_sub(start)))?;
    let (matrix_at, width_at) = if data.first() == Some(&1) {
        if data.len() < 96 {
            return None;
        }
        (52, 88)
    } else {
        if data.len() < 84 {
            return None;
        }
        (40, 76)
    };
    let matrix_a = be32(&data, matrix_at)?;
    let matrix_d = be32(&data, matrix_at + 12)?;
    let width = i32::try_from(be32(&data, width_at)? >> 16).ok()?;
    let height = i32::try_from(be32(&data, width_at + 4)? >> 16).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    if matrix_a == 0 && matrix_d == 0 {
        return Some((height, width));
    }
    Some((width, height))
}

/// The display size from the trak's tkhd; `None` when it has none or is malformed.
fn parse_trak(f: &mut File, start: u64, end: u64) -> Option<(i32, i32)> {
    let mut offset = start;
    while offset + 8 <= end {
        let header = read_at(f, offset, 8)?;
        if header.len() < 8 {
            return None;
        }
        let size = u64::from(be32(&header, 0)?);
        if size < 8 {
            return None;
        }
        let box_end = offset.saturating_add(size).min(end);
        if header.get(4..8)? == b"tkhd" {
            return parse_tkhd(f, offset + 8, box_end);
        }
        offset = box_end;
    }
    None
}

fn parse_moov(f: &mut File, start: u64, end: u64) -> Option<types::DocumentAttributeVideo> {
    let mut timescale_duration: Option<(u64, u64)> = None;
    let mut dimensions: Option<(i32, i32)> = None;
    let mut offset = start;
    while offset + 8 <= end {
        let header = read_at(f, offset, 8)?;
        if header.len() < 8 {
            return None;
        }
        let size = u64::from(be32(&header, 0)?);
        if size < 8 {
            return None;
        }
        let box_end = offset.saturating_add(size).min(end);
        let box_type = header.get(4..8)?;
        if box_type == b"mvhd" {
            timescale_duration = parse_mvhd(f, offset + 8, box_end);
        } else if box_type == b"trak" && dimensions.is_none() {
            dimensions = parse_trak(f, offset + 8, box_end);
        }
        offset = box_end;
    }
    let (timescale, duration) = timescale_duration?;
    if timescale == 0 {
        return None;
    }
    let (w, h) = dimensions?;
    #[allow(clippy::cast_precision_loss)]
    let seconds = (duration as f64 / timescale as f64).round_ties_even();
    Some(types::DocumentAttributeVideo {
        round_message: false,
        supports_streaming: true,
        nosound: false,
        duration: seconds,
        w,
        h,
        preload_prefix_size: None,
        video_start_ts: None,
        video_codec: None,
    })
}

/// `_video_send_attributes(path)`: the real video attribute of an MP4/MOV video, or `None`.
pub(crate) fn video_send_attributes(path: &Path) -> Option<enums::DocumentAttribute> {
    let name = path.to_string_lossy();
    if !guess_type(&name).unwrap_or("").starts_with("video/") {
        return None;
    }
    let mut f = File::open(path).ok()?;
    let end = f.seek(SeekFrom::End(0)).ok()?;
    let (start, stop) = find_box(&mut f, 0, end, *b"moov")?;
    parse_moov(&mut f, start, stop).map(|v| enums::DocumentAttribute::Video(Box::new(v)))
}
