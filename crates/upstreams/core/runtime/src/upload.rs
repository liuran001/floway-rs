//! Request bodies that stream spilled text from its files. Port of the
//! streaming halves of `libs/json/runtime/src/lazy-json.ts` and
//! `upstreams/core/runtime/src/http/multipart.ts`.

use std::pin::pin;
use std::sync::Arc;

use async_stream::try_stream;
use bytes::Bytes;
use floway_http::{BodyStream, BoxError, HttpError, ReplayableBody};
use floway_json::lazy_text::ExternalBlobEncoding;
use floway_json::{
    ExternalBlobRef, LazyText, LazyTextChunk, decode_canonical_base64, encode_base64, write_string_content,
};
use floway_platform::{FileStore, VerifiedBlobDescriptor, VerifiedBlobError, verify_blob_stream};
use futures_util::{Stream, StreamExt};

pub(crate) enum Segment {
    Bytes(Bytes),
    /// The blob's text, escaped as inside a JSON string.
    JsonText(Arc<ExternalBlobRef>),
    /// The blob's bytes.
    File(Arc<ExternalBlobRef>),
    /// The bytes a Base64 text encodes.
    Base64File {
        text: LazyText,
        byte_length: u64,
    },
}

impl Segment {
    fn byte_length(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::JsonText(blob) => blob.json_escaped_byte_length,
            Self::File(blob) => blob.raw_byte_length,
            Self::Base64File { byte_length, .. } => *byte_length,
        }
    }
}

pub(crate) struct SegmentedBody {
    segments: Arc<[Segment]>,
    files: Arc<FileStore>,
    content_length: u64,
}

impl SegmentedBody {
    pub fn new(segments: Vec<Segment>, files: Arc<FileStore>) -> Self {
        Self {
            content_length: segments.iter().map(Segment::byte_length).sum(),
            segments: segments.into(),
            files,
        }
    }
}

impl ReplayableBody for SegmentedBody {
    fn content_length(&self) -> u64 {
        self.content_length
    }

    fn open(&self) -> BodyStream {
        let (segments, files) = (self.segments.clone(), self.files.clone());
        Box::pin(try_stream! {
            for segment in segments.iter() {
                match segment {
                    Segment::Bytes(bytes) => yield bytes.clone(),
                    Segment::File(blob) => {
                        let mut bytes = pin!(read_blob(&files, blob));
                        while let Some(chunk) = bytes.next().await {
                            yield chunk?;
                        }
                    }
                    Segment::JsonText(blob) => {
                        let mut bytes = pin!(json_text(&files, blob));
                        while let Some(chunk) = bytes.next().await {
                            yield chunk?;
                        }
                    }
                    Segment::Base64File { text, byte_length } => {
                        let mut bytes = pin!(base64_file(&files, text, *byte_length));
                        while let Some(chunk) = bytes.next().await {
                            yield chunk?;
                        }
                    }
                }
            }
        })
    }
}

fn failure(message: impl Into<String>) -> HttpError {
    HttpError::BodySource {
        message: message.into(),
        source: None,
    }
}

fn caused(message: String, source: impl Into<BoxError>) -> HttpError {
    HttpError::BodySource {
        message,
        source: Some(source.into()),
    }
}

/// The blob's bytes, failing before the end when they are not what was
/// spilled.
fn read_blob<'b>(files: &'b FileStore, blob: &'b ExternalBlobRef) -> impl Stream<Item = Result<Bytes, HttpError>> + 'b {
    let key = &blob.file_key;
    try_stream! {
        let stream = files
            .get_stream(key)
            .await
            .map_err(|error| caused(format!("Failed to open external lazy-text blob stream {key}"), error))?
            .ok_or_else(|| failure(format!("External lazy-text blob missing: {key}")))?;
        let mut stream = pin!(verify_blob_stream(stream, VerifiedBlobDescriptor {
            file_key: key.clone(),
            byte_length: blob.raw_byte_length,
            sha256: blob.sha256.clone(),
        }));
        while let Some(chunk) = stream.next().await {
            yield chunk.map_err(|error| {
                let corrupt = error.get_ref().is_some_and(|inner| inner.is::<VerifiedBlobError>());
                let message = if corrupt {
                    error.to_string()
                } else {
                    format!("Failed reading external lazy-text blob stream {key}")
                };
                caused(message, error)
            })?;
        }
    }
}

/// The text the blob stands for.
fn read_text<'b>(
    files: &'b FileStore,
    blob: &'b ExternalBlobRef,
) -> impl Stream<Item = Result<String, HttpError>> + 'b {
    let key = &blob.file_key;
    try_stream! {
        let mut bytes = pin!(read_blob(files, blob));
        // The start of a character or of a Base64 group.
        let mut carry = Vec::new();
        match blob.encoding {
            ExternalBlobEncoding::Utf8 => {
                while let Some(chunk) = bytes.next().await {
                    carry.extend_from_slice(&chunk?);
                    let whole = match std::str::from_utf8(&carry) {
                        Ok(_) => carry.len(),
                        Err(error) if error.error_len().is_none() => error.valid_up_to(),
                        Err(error) => Err(caused(
                            format!("External lazy-text blob contains invalid UTF-8: {key}"),
                            error,
                        ))?,
                    };
                    let rest = carry.split_off(whole);
                    yield String::from_utf8(std::mem::replace(&mut carry, rest)).expect("checked above");
                }
                if !carry.is_empty() {
                    Err(failure(format!("External lazy-text blob contains invalid UTF-8 at EOF: {key}")))?;
                }
            }
            ExternalBlobEncoding::Base64Binary => {
                let mut encoded = 0;
                while let Some(chunk) = bytes.next().await {
                    carry.extend_from_slice(&chunk?);
                    let rest = carry.split_off(carry.len() - carry.len() % 3);
                    let text = encode_base64(&std::mem::replace(&mut carry, rest));
                    encoded += text.len() as u64;
                    yield text;
                }
                let tail = encode_base64(&carry);
                encoded += tail.len() as u64;
                if encoded != blob.text_byte_length {
                    Err(failure(format!(
                        "External lazy-text base64 length mismatch for {key}: expected {}, got {encoded}",
                        blob.text_byte_length
                    )))?;
                }
                yield tail;
            }
        }
    }
}

fn json_text<'b>(files: &'b FileStore, blob: &'b ExternalBlobRef) -> impl Stream<Item = Result<Bytes, HttpError>> + 'b {
    try_stream! {
        let mut texts = pin!(read_text(files, blob));
        let expected = blob.json_escaped_byte_length;
        let mut written = 0;
        while let Some(text) = texts.next().await {
            let text = text?;
            let mut escaped = String::with_capacity(text.len());
            write_string_content(&text, &mut escaped);
            written += escaped.len() as u64;
            if written > expected {
                Err(failure(format!(
                    "External lazy-text JSON-escaped length mismatch for {}: exceeded declared length ({expected})",
                    blob.file_key
                )))?;
            }
            yield Bytes::from(escaped);
        }
        if written != expected {
            Err(failure(format!(
                "External lazy-text JSON-escaped length mismatch for {}: expected {expected}, got {written}",
                blob.file_key
            )))?;
        }
    }
}

const NOT_BASE64: &str = "Invalid canonical base64 in lazy multipart file";

struct Base64Reader {
    carry: Vec<u8>,
    padded: bool,
    decoded: u64,
    expected: u64,
}

impl Base64Reader {
    fn read(&mut self, text: &str) -> Result<Bytes, HttpError> {
        if text.is_empty() {
            return Ok(Bytes::new());
        }
        let after_padding = || failure(format!("{NOT_BASE64}: unexpected characters after padding"));
        if self.padded {
            return Err(after_padding());
        }
        self.carry.extend_from_slice(text.as_bytes());
        let rest = self.carry.split_off(self.carry.len() - self.carry.len() % 4);
        let groups = std::mem::replace(&mut self.carry, rest);
        self.padded = groups.ends_with(b"=");
        if self.padded && !self.carry.is_empty() {
            return Err(after_padding());
        }
        let decoded = std::str::from_utf8(&groups)
            .ok()
            .and_then(decode_canonical_base64)
            .ok_or_else(|| failure(NOT_BASE64))?;
        self.decoded += decoded.len() as u64;
        if self.decoded > self.expected {
            let expected = self.expected;
            return Err(failure(format!(
                "Lazy multipart file decoded byteLength mismatch: expected {expected}, got more than {expected}"
            )));
        }
        Ok(decoded.into())
    }

    fn finish(&self) -> Result<(), HttpError> {
        if !self.carry.is_empty() {
            return Err(failure(format!("{NOT_BASE64}: truncated base64 group")));
        }
        if self.decoded != self.expected {
            return Err(failure(format!(
                "Lazy multipart file decoded byteLength mismatch: expected {}, got {}",
                self.expected, self.decoded
            )));
        }
        Ok(())
    }
}

fn base64_file<'b>(
    files: &'b FileStore,
    text: &'b LazyText,
    byte_length: u64,
) -> impl Stream<Item = Result<Bytes, HttpError>> + 'b {
    try_stream! {
        let mut reader = Base64Reader { carry: Vec::new(), padded: false, decoded: 0, expected: byte_length };
        for chunk in text.chunks() {
            match chunk {
                LazyTextChunk::Inline(text) => yield reader.read(text)?,
                LazyTextChunk::Blob(blob) => {
                    let mut texts = pin!(read_text(files, blob));
                    while let Some(text) = texts.next().await {
                        yield reader.read(&text?)?;
                    }
                }
            }
        }
        reader.finish()?;
    }
}
