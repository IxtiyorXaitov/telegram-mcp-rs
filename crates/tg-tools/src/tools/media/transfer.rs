//! `upload.saveBigFilePart`) and `download_media` (`upload.getFile` in chunks, on the DC that
//! holds the file).

use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::path::Path;

use tg_client::{Error, ResolveError};
use tl_api::{enums, functions, types};

use super::util::Md5;
use crate::runtime::TgClient;

/// A random 64-bit id (`helpers.generate_random_long`).
pub(crate) fn random_long() -> i64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    h.write_u128(nanos);
    h.write_usize(std::process::id() as usize);
    i64::from_ne_bytes(h.finish().to_ne_bytes())
}

/// `utils.get_appropriated_part_size`, in KiB.
pub(crate) fn part_size_kb(size: u64) -> u64 {
    if size <= 104_857_600 {
        128
    } else if size <= 786_432_000 {
        256
    } else {
        512
    }
}

/// What `client.upload_file` returned.
pub(crate) struct Uploaded {
    /// The handle for `InputMediaUploaded*`.
    pub file: enums::InputFile,
    /// The name sent with the file.
    pub name: String,
    /// Size of a small upload (`InputSizedFile.size`); `None` for a big file.
    pub size: Option<u64>,
    /// MD5 of a small upload; `None` for a big file.
    pub md5: Option<String>,
}

fn local_error(e: &std::io::Error) -> ResolveError {
    ResolveError::NotFound(e.to_string())
}

/// `client.upload_file(path, part_size_kb=...)`.
pub(crate) async fn upload_file(
    client: &TgClient,
    path: &Path,
    part_kb: Option<u64>,
) -> Result<Uploaded, ResolveError> {
    let mut file = std::fs::File::open(path).map_err(|e| local_error(&e))?;
    let size = file.metadata().map_err(|e| local_error(&e))?.len();
    let part_kb = part_kb.unwrap_or_else(|| part_size_kb(size));
    let part_size = part_kb * 1024;
    let file_id = random_long();
    let name = path
        .file_name()
        .map_or_else(|| file_id.to_string(), |n| n.to_string_lossy().into_owned());
    let is_big = size > 10 * 1024 * 1024;
    let part_count = size.div_ceil(part_size);
    let total = i32::try_from(part_count).unwrap_or(i32::MAX);
    let mut md5 = Md5::new();
    let mut buf = vec![0u8; usize::try_from(part_size).unwrap_or(131_072)];
    for index in 0..part_count {
        let want = usize::try_from((size - index * part_size).min(part_size)).unwrap_or(0);
        let part = buf.get_mut(..want).unwrap_or_default();
        file.read_exact(part).map_err(|e| local_error(&e))?;
        let part = part.to_vec();
        let file_part = i32::try_from(index).unwrap_or(i32::MAX);
        let ok = if is_big {
            client
                .invoke(&functions::upload::SaveBigFilePart {
                    file_id,
                    file_part,
                    file_total_parts: total,
                    bytes: part,
                })
                .await?
        } else {
            md5.update(&part);
            client
                .invoke(&functions::upload::SaveFilePart {
                    file_id,
                    file_part,
                    bytes: part,
                })
                .await?
        };
        if !ok {
            return Err(ResolveError::NotFound(format!(
                "Failed to upload file part {index}."
            )));
        }
    }
    if is_big {
        return Ok(Uploaded {
            file: enums::InputFile::Big(Box::new(types::InputFileBig {
                id: file_id,
                parts: total,
                name: name.clone(),
            })),
            name,
            size: None,
            md5: None,
        });
    }
    let digest = md5.hexdigest();
    Ok(Uploaded {
        file: enums::InputFile::InputFile(Box::new(types::InputFile {
            id: file_id,
            parts: total,
            name: name.clone(),
            md5_checksum: digest.clone(),
        })),
        name,
        size: Some(size),
        md5: Some(digest),
    })
}

/// A file Telegram can send back with `upload.getFile`.
#[derive(Clone)]
pub(crate) struct Remote {
    pub location: enums::InputFileLocation,
    pub dc_id: i32,
    /// Declared size, when known.
    pub size: Option<i64>,
}

/// Why a download stopped.
pub(crate) enum DownloadError {
    /// More bytes arrived than `limit` allows.
    TooLarge,
    /// The request failed.
    Failed(ResolveError),
}

impl From<Error> for DownloadError {
    fn from(e: Error) -> Self {
        Self::Failed(ResolveError::Rpc(e))
    }
}

/// `client.download_file(location, bytes)`, aborting once more than `limit` bytes arrived or
/// the declared size is above it.
pub(crate) async fn download(
    client: &TgClient,
    remote: &Remote,
    limit: Option<u64>,
) -> Result<Vec<u8>, DownloadError> {
    let declared = remote.size.and_then(|s| u64::try_from(s).ok());
    if let (Some(limit), Some(total)) = (limit, declared)
        && total > limit
    {
        return Err(DownloadError::TooLarge);
    }
    let part = i32::try_from(part_size_kb(declared.unwrap_or(0)) * 1024).unwrap_or(131_072);
    let home = client.home_dc().await;
    let mut dc = remote.dc_id;
    let mut out = Vec::new();
    let mut offset: i64 = 0;
    let mut migrations = 0u32;
    loop {
        let req = functions::upload::GetFile {
            precise: false,
            cdn_supported: false,
            location: remote.location.clone(),
            offset,
            limit: part,
        };
        let answer = if dc == 0 || Some(dc) == home {
            client.invoke(&req).await
        } else {
            client.invoke_in_dc(dc, &req).await
        };
        let answer = match answer {
            Ok(a) => a,
            Err(Error::Rpc(rpc)) if rpc.class_name == "FileMigrateError" && migrations < 3 => {
                migrations += 1;
                if let Some(to) = rpc.migrate_dc() {
                    dc = to;
                    continue;
                }
                return Err(DownloadError::Failed(ResolveError::Rpc(Error::Rpc(rpc))));
            }
            Err(e) => return Err(e.into()),
        };
        let enums::upload::File::File(f) = answer else {
            return Err(DownloadError::Failed(ResolveError::NotFound(
                "The file is served from a CDN, which is not supported".into(),
            )));
        };
        let got = f.bytes.len();
        out.extend_from_slice(&f.bytes);
        if let Some(limit) = limit
            && out.len() as u64 > limit
        {
            return Err(DownloadError::TooLarge);
        }
        if got < usize::try_from(part).unwrap_or(0) {
            break;
        }
        offset += i64::from(part);
    }
    Ok(out)
}

/// `_get_thumb(sizes, None)`'s sort key.
fn size_key(size: &enums::PhotoSize) -> (u8, i64) {
    match size {
        enums::PhotoSize::PhotoStrippedSize(s) => (1, i64::try_from(s.bytes.len()).unwrap_or(0)),
        enums::PhotoSize::PhotoCachedSize(s) => (1, i64::try_from(s.bytes.len()).unwrap_or(0)),
        enums::PhotoSize::PhotoSize(s) => (1, i64::from(s.size)),
        enums::PhotoSize::Progressive(s) => {
            (1, i64::from(s.sizes.iter().copied().max().unwrap_or(0)))
        }
        _ => (0, 0),
    }
}

/// One entry of the sorted size list: a photo size or a video size.
pub(crate) enum Thumb<'a> {
    Photo(&'a enums::PhotoSize),
    Video(&'a types::VideoSize),
    /// A video size that is not a `videoSize` (emoji or sticker markup).
    Other,
}

/// `_get_thumb(sizes + video_sizes, thumb)` for `thumb` = `None` (largest) or an index.
pub(crate) fn pick_thumb<'a>(
    sizes: &'a [enums::PhotoSize],
    video_sizes: &'a [enums::VideoSize],
    index: Option<isize>,
) -> Option<Thumb<'a>> {
    let mut all: Vec<((u8, i64), Thumb<'a>)> = sizes
        .iter()
        .filter(|s| !matches!(s, enums::PhotoSize::PhotoPathSize(_)))
        .map(|s| (size_key(s), Thumb::Photo(s)))
        .collect();
    for v in video_sizes {
        match v {
            enums::VideoSize::VideoSize(v) => all.push(((2, i64::from(v.size)), Thumb::Video(v))),
            _ => all.push(((0, 0), Thumb::Other)),
        }
    }
    all.sort_by_key(|(k, _)| *k);
    let n = isize::try_from(all.len()).unwrap_or(isize::MAX);
    let i = match index {
        None => n - 1,
        Some(i) if i < 0 => n + i,
        Some(i) => i,
    };
    if i < 0 || i >= n {
        return None;
    }
    all.into_iter()
        .nth(usize::try_from(i).ok()?)
        .map(|(_, t)| t)
}
