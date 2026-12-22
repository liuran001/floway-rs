//! Telling images apart by their first bytes. Port of
//! `pipelines/common/lib/image-bytes.ts`.

use std::borrow::Cow;

use anyhow::{Result, bail};
use bytes::Bytes;
use floway_json::{
    ExternalBlobEncoding, ExternalBlobRef, LazyTextChunk, Text, UnspillError, Unspiller, decode_forgiving_base64,
    encode_base64,
};
use floway_platform::FileStore;
use floway_protocols::common::FileContent;

use super::Services;

/// What tells the type of an image: `IMAGE_HEADER_SNIFF_BYTES`.
const HEADER_LENGTH: usize = 12;

/// `EditMime`: the formats that OpenAI edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditFormat {
    Png,
    Jpeg,
    Webp,
}

impl EditFormat {
    /// `editSupportedMime`.
    pub fn of_mime_type(mime_type: &str) -> Option<Self> {
        match mime_type {
            "image/png" | "image/x-png" => Some(Self::Png),
            "image/jpeg" | "image/jpg" | "image/pjpeg" => Some(Self::Jpeg),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    /// `editFileExt`.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }
}

/// `sniffImageMimeFromPrefix`.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn blob_prefix(blob: &ExternalBlobRef, length: usize, files: &FileStore) -> Result<Vec<u8>> {
    let length = blob.raw_byte_length.min(length as u64);
    let bytes = files.prefix_blocking(&blob.file_key, length)?;
    let bytes = bytes.ok_or_else(|| UnspillError::Missing(blob.file_key.clone()))?;
    if (bytes.len() as u64) < length {
        bail!(UnspillError::Size {
            key: blob.file_key.clone(),
            expected: blob.raw_byte_length,
            actual: bytes.len() as u64,
        });
    }
    Ok(bytes)
}

/// The type of an image in Base64 of which only the beginning is read:
/// `readLazyImageHeaderPrefix` and `sniffImageMimeFromPrefix`.
pub fn sniff_base64(image: &Text, files: &FileStore) -> Result<Option<&'static str>> {
    const LENGTH: usize = HEADER_LENGTH.div_ceil(3) * 4;
    let mut start = String::new();
    let mut add = |text: &str| start.extend(text.chars().take(LENGTH - start.len().min(LENGTH)));
    match image {
        Text::Inline(text) => add(text),
        Text::Lazy(lazy) => {
            for chunk in lazy.chunks() {
                match chunk {
                    LazyTextChunk::Inline(text) => add(text),
                    LazyTextChunk::Blob(blob) if blob.encoding == ExternalBlobEncoding::Base64Binary => {
                        add(&encode_base64(&blob_prefix(blob, HEADER_LENGTH, files)?));
                    }
                    LazyTextChunk::Blob(blob) => bail!("Unexpected non-binary lazy image blob: {}", blob.file_key),
                }
            }
        }
    }
    start.truncate(start.len() / 4 * 4);
    Ok(sniff(&decode_forgiving_base64(&start)?))
}

/// The type of an image whose bytes say it, or else as `stated`.
async fn mime_type(services: &Services, image: &FileContent, stated: &str) -> Result<Cow<'static, str>> {
    let sniffed = match image {
        FileContent::Bytes(bytes) => sniff(bytes),
        FileContent::LazyBase64 { text, .. } => {
            let text = text.clone();
            services.read_files(move |files| sniff_base64(&text, files)).await?
        }
    };
    Ok(sniffed.map_or_else(|| stated.to_owned().into(), Cow::Borrowed))
}

/// The format of an image that OpenAI edits, or else all of its bytes.
pub async fn edit_format(services: &Services, image: &FileContent, stated: &str) -> Result<Result<EditFormat, Bytes>> {
    if let Some(format) = EditFormat::of_mime_type(&mime_type(services, image, stated).await?) {
        return Ok(Ok(format));
    }
    Ok(Err(match image {
        FileContent::Bytes(bytes) => bytes.clone(),
        FileContent::LazyBase64 { text, .. } => {
            let text = text.clone();
            let read = move |files: &FileStore| Unspiller::new(files).text(&text);
            decode_forgiving_base64(&services.read_files(read).await?)?.into()
        }
    }))
}
