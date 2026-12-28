//! `fetchOnStream`: one HTTP/1.1 request over an established stream.

use bytes::Bytes;
use futures_util::StreamExt;
use http::HeaderMap;
use tokio::io::AsyncWriteExt;

use crate::body::{ReplayableBody, RequestBody, ResponseBody};
use crate::decode::decode_content_encoding;
use crate::error::{HttpError, ProtocolErrorCode};
use crate::io::BoxedIo;
use crate::parser::{RawResponse, parse_http_response};
use crate::request::{HttpRequest, StreamHead, bun_fetch_head, normalize_request_head};

/// Plaintext size of one body write. Each write maps 1:1 to one record on a
/// record-framed stream (TLS, Shadowsocks), as in the TS layer.
const BODY_WRITE_CHUNK_SIZE: usize = 16384;

/// A final (non-1xx) upstream response.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    /// The reason phrase exactly as received.
    pub status_text: String,
    pub headers: HeaderMap,
    pub body: ResponseBody,
}

/// Run `request` over `stream` and parse the response. The head goes out in
/// one write, joined behind `prefix`; the body follows in writes of at most
/// 16 KiB, and the response is read once the request is fully written. The
/// connection is single-use (`Connection: close`) and closes once the body
/// is read to its end or dropped.
pub async fn fetch_on_stream(
    stream: BoxedIo,
    request: &HttpRequest,
    prefix: Option<Bytes>,
) -> Result<HttpResponse, HttpError> {
    fetch_on_stream_with(stream, request, prefix, &StreamHead::FetchOnStream).await
}

/// [`fetch_on_stream`] with the head of `head`.
pub async fn fetch_on_stream_with(
    mut stream: BoxedIo,
    request: &HttpRequest,
    prefix: Option<Bytes>,
    head: &StreamHead,
) -> Result<HttpResponse, HttpError> {
    let headers = match head {
        StreamHead::FetchOnStream => normalize_request_head(request)?,
        StreamHead::BunFetch { authority } => bun_fetch_head(request, authority)?,
    };

    let prefix = prefix.unwrap_or_default();
    let mut head = Vec::with_capacity(prefix.len() + 256);
    head.extend_from_slice(&prefix);
    head.extend_from_slice(request.method.as_bytes());
    head.push(b' ');
    head.extend_from_slice(request.path.as_bytes());
    head.extend_from_slice(b" HTTP/1.1\r\n");
    for (name, value) in &headers {
        head.extend_from_slice(name.as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    write(&mut stream, &head).await?;
    drop(head);

    match &request.body {
        None => {}
        Some(RequestBody::Bytes(bytes)) => write_bytes(&mut stream, bytes).await?,
        Some(RequestBody::Replayable(body)) => write_stream_body(&mut stream, body.as_ref()).await?,
    }

    to_response(parse_http_response(stream).await?)
}

async fn write(stream: &mut BoxedIo, bytes: &[u8]) -> Result<(), HttpError> {
    stream.write_all(bytes).await.map_err(HttpError::from_io)?;
    stream.flush().await.map_err(HttpError::from_io)
}

async fn write_bytes(stream: &mut BoxedIo, bytes: &[u8]) -> Result<(), HttpError> {
    for chunk in bytes.chunks(BODY_WRITE_CHUNK_SIZE) {
        write(stream, chunk).await?;
    }
    Ok(())
}

async fn write_stream_body(stream: &mut BoxedIo, body: &dyn ReplayableBody) -> Result<(), HttpError> {
    let declared = body.content_length();
    let mut source = body.open();
    let mut written = 0u64;
    while let Some(chunk) = source.next().await {
        let chunk = chunk?;
        written += chunk.len() as u64;
        if written > declared {
            return Err(HttpError::Local(
                "HTTP request body stream exceeded its declared content length".into(),
            ));
        }
        write_bytes(stream, &chunk).await?;
    }
    if written != declared {
        return Err(HttpError::Local(
            "HTTP request body stream ended before its declared content length".into(),
        ));
    }
    Ok(())
}

/// Fetch §response-class `reason-phrase`: HTAB, SP, VCHAR or obs-text, as
/// the Web `Response` constructor holds `statusText` to.
fn is_reason_phrase(text: &str) -> bool {
    text.chars()
        .all(|c| c == '\t' || (' '..='~').contains(&c) || ('\u{80}'..='\u{ff}').contains(&c))
}

fn invalid_status_text() -> HttpError {
    HttpError::Local("Invalid statusText".into())
}

/// `toWebResponse`.
fn to_response(raw: RawResponse) -> Result<HttpResponse, HttpError> {
    let RawResponse {
        status,
        status_text,
        mut headers,
        body,
    } = raw;
    if !(200..=599).contains(&status) {
        return Err(HttpError::protocol(
            ProtocolErrorCode::BadStatusLine,
            format!("status {status} is outside the Web Response constructible range 200..599"),
            Some("WHATWG Fetch §response-class"),
        ));
    }
    // RFC 9110 §15.3.5, §15.4.5: 204 and 304 carry no body.
    if status == 204 || status == 304 {
        drop(body);
        if !is_reason_phrase(&status_text) {
            return Err(invalid_status_text());
        }
        return Ok(HttpResponse {
            status,
            status_text,
            headers,
            body: ResponseBody::empty(),
        });
    }
    let body = decode_content_encoding(body, &mut headers)?;
    if !is_reason_phrase(&status_text) {
        return Err(invalid_status_text());
    }
    Ok(HttpResponse {
        status,
        status_text,
        headers,
        body: ResponseBody::from_stream(body),
    })
}
