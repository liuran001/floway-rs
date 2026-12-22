//! Port of `upstreams/core/runtime/src/http/body.ts` and the serializing half
//! of `multipart.ts`.

use std::fmt::Write as _;
use std::sync::Arc;

use anyhow::{Result, bail};
use bytes::Bytes;
use floway_http::{HttpHeaders, RequestBody};
use floway_json::lazy_text::ExternalBlobEncoding;
use floway_json::{Json, JsonPart, LazyTextChunk, Text, encode_hex, parse, string, write_string};
use floway_platform::FileStore;
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{BufferedHttpBody, FileContent, HttpMultipartPart, HttpRequestBody, PartValue};

use crate::http::{ResponseHead, UpstreamContractError};
use crate::upload::{Segment, SegmentedBody};

const SNIPPET_LENGTH: usize = 1024;

/// `formatBufferedBodySnippet`: the start of a body for an error message.
pub fn body_snippet(body: &BufferedHttpBody) -> String {
    let text = match body {
        BufferedHttpBody::None => String::new(),
        BufferedHttpBody::Text(text) => text.clone(),
        BufferedHttpBody::Bytes(bytes) => String::from_utf8_lossy(without_bom(bytes)).into_owned(),
        BufferedHttpBody::Json(value) => value.stringify().expect("a response body holds no spilled text"),
    };
    if text.is_empty() {
        return "<empty>".into();
    }
    match string::truncated(&text, SNIPPET_LENGTH) {
        Some(start) => format!("{start}...[truncated]"),
        None => text,
    }
}

fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

/// `parseBufferedHttpBody`: a body by its content type, or by its look when it
/// has none. JSON numbers keep their spelling.
pub fn parse_buffered_body(bytes: Bytes, content_type: Option<&str>) -> BufferedHttpBody {
    if bytes.is_empty() {
        return BufferedHttpBody::None;
    }
    let Ok(text) = std::str::from_utf8(without_bom(&bytes)) else {
        return BufferedHttpBody::Bytes(bytes);
    };
    let content_type = content_type.filter(|value| !string::trim(value).is_empty());
    let is_json = content_type.is_some_and(|value| MediaType::parse(value).is_some_and(|media| media.is_json()));
    if content_type.is_none() || is_json {
        match parse(string::trim(text)) {
            Ok(value) if is_json || matches!(value, Json::Object(_) | Json::Array(_)) => {
                return BufferedHttpBody::Json(value);
            }
            _ => {}
        }
    }
    BufferedHttpBody::Text(text.to_owned())
}

/// `decodeJsonObjectFromBufferedBody`.
pub fn decode_json_object(body: &BufferedHttpBody, head: &ResponseHead) -> Result<Json, UpstreamContractError> {
    let status = head.status;
    let error = |what: &str, snippet: String| {
        let shown = if snippet == "<empty>" { "empty body" } else { &snippet };
        UpstreamContractError::new(
            format!("Upstream returned {what} ({status}): {shown}"),
            head,
            snippet.clone(),
        )
    };
    match body {
        BufferedHttpBody::Json(value @ Json::Object(_)) => Ok(value.clone()),
        BufferedHttpBody::Json(_) => Err(error("non-object JSON", body_snippet(body))),
        BufferedHttpBody::Text(text) if string::trim(text).is_empty() => Err(error("invalid JSON", "<empty>".into())),
        _ => Err(error("invalid JSON", body_snippet(body))),
    }
}

/// `serializeHttpRequestBody`: the body as it is sent, with the headers that
/// describe it.
pub fn serialize_request_body(
    body: HttpRequestBody,
    headers: &mut HttpHeaders,
    files: &Arc<FileStore>,
) -> Result<Option<RequestBody>> {
    Ok(match body {
        HttpRequestBody::None => None,
        HttpRequestBody::Json(value) => {
            if !headers.has("content-type") {
                headers.set("content-type", "application/json");
            }
            Some(json_body(&value, files))
        }
        HttpRequestBody::Multipart(parts) => {
            let boundary = encode_hex(&rand::random::<[u8; 16]>());
            let body = multipart_body(&parts, &boundary, files)?;
            headers.set("content-type", format!("multipart/form-data; boundary={boundary}"));
            Some(body)
        }
        HttpRequestBody::Text(text) => Some(RequestBody::Bytes(text.into())),
        HttpRequestBody::Bytes { bytes, media_type } => {
            if let Some(media_type) = media_type.filter(|media_type| !string::trim(media_type).is_empty())
                && !headers.has("content-type")
            {
                headers.set("content-type", media_type);
            }
            Some(RequestBody::Bytes(bytes))
        }
    })
}

/// `jsonReplayableBody`.
pub fn json_body(value: &Json, files: &Arc<FileStore>) -> RequestBody {
    let mut segments: Vec<Segment> = value
        .json_parts()
        .into_iter()
        .map(|part| match part {
            JsonPart::Text(text) => Segment::Bytes(text.into()),
            JsonPart::Blob(blob) => Segment::JsonText(blob),
        })
        .collect();
    match (segments.pop(), segments.is_empty()) {
        (Some(Segment::Bytes(bytes)), true) => RequestBody::Bytes(bytes),
        (last, _) => {
            segments.extend(last);
            RequestBody::Replayable(Arc::new(SegmentedBody::new(segments, files.clone())))
        }
    }
}

fn quoted_parameter(value: &str) -> String {
    value.replace('\r', "%0D").replace('\n', "%0A").replace('"', "%22")
}

/// `encodeMultipartBody`: <https://www.rfc-editor.org/rfc/rfc7578>.
fn multipart_body(parts: &[HttpMultipartPart], boundary: &str, files: &Arc<FileStore>) -> Result<RequestBody> {
    let mut segments = Vec::new();
    // Text collects until a file's own bytes follow it.
    let mut text = String::new();
    for part in parts {
        write!(
            text,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"",
            quoted_parameter(&part.name)
        )?;
        match &part.value {
            PartValue::Text(value) => write!(text, "\r\n\r\n{value}")?,
            PartValue::File(file) => {
                let media_type = match file.media_type.as_str() {
                    "" => "application/octet-stream",
                    invalid if invalid.contains(['\r', '\n']) => {
                        let mut quoted = String::new();
                        write_string(invalid, &mut quoted);
                        bail!("Invalid multipart Content-Type value: {quoted}");
                    }
                    media_type => media_type,
                };
                write!(
                    text,
                    "; filename=\"{}\"\r\nContent-Type: {media_type}\r\n\r\n",
                    quoted_parameter(&file.name)
                )?;
                segments.push(Segment::Bytes(std::mem::take(&mut text).into()));
                segments.push(file_segment(&file.content)?);
            }
        }
        text.push_str("\r\n");
    }
    write!(text, "--{boundary}--\r\n")?;
    segments.push(Segment::Bytes(text.into()));
    Ok(RequestBody::Replayable(Arc::new(SegmentedBody::new(
        segments,
        files.clone(),
    ))))
}

fn file_segment(content: &FileContent) -> Result<Segment> {
    Ok(match content {
        FileContent::Bytes(bytes) => Segment::Bytes(bytes.clone()),
        FileContent::LazyBase64 { text, byte_length } => match text {
            Text::Lazy(lazy) => match lazy.chunks() {
                [LazyTextChunk::Blob(blob)] if blob.encoding == ExternalBlobEncoding::Base64Binary => {
                    if *byte_length != blob.raw_byte_length {
                        bail!(
                            "Lazy multipart file byteLength mismatch for {}: expected {}, got {byte_length}",
                            blob.file_key,
                            blob.raw_byte_length
                        );
                    }
                    Segment::File(blob.clone())
                }
                _ => Segment::Base64File {
                    text: lazy.clone(),
                    byte_length: *byte_length,
                },
            },
            Text::Inline(_) => bail!("A lazy multipart file holds no spilled text"),
        },
    })
}
