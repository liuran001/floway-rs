//! `parser.ts`, `read-head-section.ts` and `chunked.ts`: the HTTP/1.1
//! response off a dialed stream, framed exactly as the TS parser frames it.

use bytes::{Buf, Bytes, BytesMut};
use futures_util::stream;
use http::{HeaderMap, HeaderName, HeaderValue};
use tokio::io::AsyncReadExt;

use crate::body::BodyStream;
use crate::error::{HttpError, ProtocolErrorCode};
use crate::grammar::{
    find_crlf_from, find_double_crlf_from, forbidden_value_unit, is_token, js_trim, json_string, text_decode, trim_ows,
};
use crate::io::BoxedIo;

const HEADER_BUFFER_CAP: usize = 64 * 1024;
const MAX_HEADER_COUNT: usize = 100;
const MAX_CHUNK_SIZE_LINE: usize = 1024;
const MAX_TRAILERS_BYTES: usize = 64 * 1024;
/// Room kept for one read: a Node socket delivers at most 64 KiB a chunk.
const READ_CAPACITY: usize = 64 * 1024;

fn protocol(code: ProtocolErrorCode, message: impl Into<String>, rfc: Option<&'static str>) -> HttpError {
    HttpError::protocol(code, message, rfc)
}

/// The readable side of the stream, one chunk per read.
pub(crate) struct Wire {
    io: BoxedIo,
    buf: BytesMut,
}

impl Wire {
    pub(crate) fn new(io: BoxedIo) -> Self {
        Self {
            io,
            buf: BytesMut::new(),
        }
    }

    /// The next chunk the stream delivers, or `None` at EOF.
    async fn read(&mut self) -> Result<Option<Bytes>, HttpError> {
        self.buf.reserve(READ_CAPACITY);
        let n = self.io.read_buf(&mut self.buf).await.map_err(HttpError::from_io)?;
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(self.buf.split().freeze()))
    }

    pub(crate) fn into_io(self) -> BoxedIo {
        debug_assert!(self.buf.is_empty(), "every read hands out what it got");
        self.io
    }
}

/// How a head reader names its failures (`ReadHeadSectionOptions`).
pub(crate) struct HeadMessages {
    pub(crate) context: &'static str,
    pub(crate) eof: fn(usize) -> String,
    pub(crate) overflow: fn(usize) -> String,
}

const RESPONSE_HEAD: HeadMessages = HeadMessages {
    context: "response headers",
    eof: |got| format!("unexpected EOF before headers; got {got} bytes"),
    overflow: |cap| format!("HTTP/1.1 response headers exceeded {cap} bytes without a terminator"),
};

/// A final response head and its framed body, before `toWebResponse`.
pub(crate) struct RawResponse {
    pub(crate) status: u16,
    pub(crate) status_text: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: BodyStream,
}

struct ResponseHead {
    status: u16,
    status_text: String,
    headers: HeaderMap,
    content_lengths: Vec<String>,
    transfer_encodings: Vec<String>,
    remainder: Bytes,
}

/// `parseHttpResponse`: 1xx interim heads are read and discarded.
pub(crate) async fn parse_http_response(io: BoxedIo) -> Result<RawResponse, HttpError> {
    let mut wire = Wire::new(io);
    let mut buffered = Bytes::new();
    loop {
        let head = read_response_head(&mut wire, buffered).await?;
        if (100..200).contains(&head.status) {
            buffered = head.remainder;
            continue;
        }
        return finalize_response(wire, head);
    }
}

/// `readHeadSection`: the status line, the header lines, and the bytes
/// after the blank line.
pub(crate) async fn read_head_section(
    wire: &mut Wire,
    pre_buffered: Bytes,
    messages: &HeadMessages,
) -> Result<(String, Vec<String>, Bytes), HttpError> {
    let mut buffer = BytesMut::from(pre_buffered);
    let mut header_end = find_double_crlf_from(&buffer, 0);
    while header_end.is_none() {
        let scan_from = buffer.len().saturating_sub(3);
        let Some(chunk) = wire.read().await? else {
            return Err(protocol(ProtocolErrorCode::Eof, (messages.eof)(buffer.len()), None));
        };
        buffer.extend_from_slice(&chunk);
        header_end = find_double_crlf_from(&buffer, scan_from);
        if header_end.is_none() && buffer.len() > HEADER_BUFFER_CAP {
            return Err(protocol(
                ProtocolErrorCode::HeaderBufferOverflow,
                (messages.overflow)(HEADER_BUFFER_CAP),
                None,
            ));
        }
    }
    let header_end = header_end.expect("the loop ends on a terminator");
    let remainder = buffer.split_off(header_end + 4).freeze();
    let header_bytes = &buffer[..header_end];
    // `decodeAsciiHeaderSection`.
    if let Some(offset) = header_bytes.iter().position(|b| *b >= 0x80) {
        return Err(protocol(
            ProtocolErrorCode::BadHeaders,
            format!(
                "non-ASCII byte 0x{:02x} at offset {offset} in {}",
                header_bytes[offset], messages.context
            ),
            Some("RFC 9112 §5"),
        ));
    }
    let text = String::from_utf8_lossy(header_bytes);
    let mut lines = text.split("\r\n").map(str::to_owned);
    let status_line = lines.next().unwrap_or_default();
    Ok((status_line, lines.collect(), remainder))
}

/// `STATUS_LINE`, `/^HTTP\/(?:1\.[01]) (\d{3}) (\S.*|)$/`, on an ASCII line.
pub(crate) fn match_status_line(line: &str) -> Option<(u16, &str)> {
    let rest = line.strip_prefix("HTTP/1.")?;
    let rest = rest.strip_prefix('0').or_else(|| rest.strip_prefix('1'))?;
    let rest = rest.strip_prefix(' ')?;
    let digits = rest.get(..3)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let reason = rest[3..].strip_prefix(' ')?;
    // `\S` is not ECMAScript whitespace; `.` is not a line terminator.
    let first_ok = reason
        .bytes()
        .next()
        .is_none_or(|b| !matches!(b, b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r' | b' '));
    if !first_ok || reason.bytes().any(|b| b == b'\n' || b == b'\r') {
        return None;
    }
    Some((digits.parse().expect("three ASCII digits"), reason))
}

async fn read_response_head(wire: &mut Wire, pre_buffered: Bytes) -> Result<ResponseHead, HttpError> {
    let (status_line, lines, remainder) = read_head_section(wire, pre_buffered, &RESPONSE_HEAD).await?;
    if !status_line.starts_with("HTTP/") {
        return Err(protocol(
            ProtocolErrorCode::BadStatusLine,
            format!("status line does not begin with HTTP/: {}", json_string(&status_line)),
            Some("RFC 9112 §4"),
        ));
    }
    let Some((status, reason)) = match_status_line(&status_line) else {
        return Err(protocol(
            ProtocolErrorCode::BadStatusLine,
            format!("bad status line: {}", json_string(&status_line)),
            Some("RFC 9112 §4"),
        ));
    };
    let status_text = reason.trim_end_matches([' ', '\t']).to_owned();

    if lines.len() > MAX_HEADER_COUNT {
        return Err(protocol(
            ProtocolErrorCode::TooManyHeaders,
            format!(
                "HTTP/1.1 response has {} header lines (max {MAX_HEADER_COUNT})",
                lines.len()
            ),
            None,
        ));
    }
    let mut headers = HeaderMap::with_capacity(lines.len());
    let mut content_lengths = Vec::new();
    let mut transfer_encodings = Vec::new();
    for line in &lines {
        if line.starts_with([' ', '\t']) {
            return Err(protocol(
                ProtocolErrorCode::ObsFold,
                "obs-fold not supported (RFC 9112 §5.2)",
                Some("RFC 9112 §5.2"),
            ));
        }
        let Some(colon) = line.find(':') else {
            return Err(protocol(
                ProtocolErrorCode::BadHeaders,
                format!("header line missing colon: {}", json_string(line)),
                Some("RFC 9112 §5"),
            ));
        };
        let name = &line[..colon];
        if !is_token(name) {
            return Err(protocol(
                ProtocolErrorCode::BadHeaders,
                format!("invalid header name: {}", json_string(name)),
                Some("RFC 9110 §5.1"),
            ));
        }
        let value = trim_ows(&line[colon + 1..]);
        if let Some(unit) = forbidden_value_unit(value) {
            return Err(protocol(
                ProtocolErrorCode::BadHeaders,
                format!(
                    "invalid control byte 0x{unit:02x} in header value for {}",
                    json_string(name)
                ),
                Some("RFC 9110 §5.5"),
            ));
        }
        if name.eq_ignore_ascii_case("content-length") {
            content_lengths.push(value.to_owned());
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            transfer_encodings.push(value.to_owned());
        }
        // A token name and a control-free ASCII value are what `HeaderMap`
        // accepts.
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| HttpError::Local(error.to_string()))?;
        let value = HeaderValue::from_str(value).map_err(|error| HttpError::Local(error.to_string()))?;
        headers.append(name, value);
    }

    Ok(ResponseHead {
        status,
        status_text,
        headers,
        content_lengths,
        transfer_encodings,
        remainder,
    })
}

/// `String(parseInt(raw, 10)) === raw` with a non-negative result: a
/// canonical decimal integer that a double holds exactly as written.
fn parse_content_length(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: f64 = raw.parse().ok()?;
    // Below 1e21 `Number#toString` prints every integral double in plain
    // decimal, as Rust's `Display` does; at or above it, exponent form,
    // which never equals a digit string.
    if value >= 1e21 || format!("{value}") != raw {
        return None;
    }
    Some(value as u64)
}

fn finalize_response(wire: Wire, head: ResponseHead) -> Result<RawResponse, HttpError> {
    let ResponseHead {
        status,
        status_text,
        mut headers,
        content_lengths,
        transfer_encodings,
        remainder,
    } = head;

    if !transfer_encodings.is_empty() && !content_lengths.is_empty() {
        return Err(protocol(
            ProtocolErrorCode::ClAndTe,
            "HTTP/1.1 response has both Transfer-Encoding and Content-Length",
            Some("RFC 9112 §6.3"),
        ));
    }
    if content_lengths.len() > 1 {
        return Err(protocol(
            ProtocolErrorCode::MultipleCl,
            format!("HTTP/1.1 response has {} Content-Length headers", content_lengths.len()),
            Some("RFC 9112 §6.3"),
        ));
    }

    let te_tokens: Vec<String> = transfer_encodings
        .iter()
        .flat_map(|value| value.split(','))
        .map(|token| js_trim(token).to_lowercase())
        .filter(|token| !token.is_empty())
        .collect();
    let te_is_chunked = te_tokens.last().is_some_and(|token| token == "chunked");
    if !te_tokens.is_empty() && !te_is_chunked {
        return Err(protocol(
            ProtocolErrorCode::TeNotChunked,
            format!(
                "HTTP/1.1 response has Transfer-Encoding without chunked: {}",
                te_tokens.join(",")
            ),
            Some("RFC 9112 §6.1"),
        ));
    }
    if te_tokens.iter().filter(|token| *token == "chunked").count() > 1 {
        return Err(protocol(
            ProtocolErrorCode::TeDoubleChunked,
            "HTTP/1.1 response has chunked listed more than once in Transfer-Encoding",
            Some("RFC 9112 §6.1"),
        ));
    }

    let body = if te_is_chunked {
        headers.remove(http::header::TRANSFER_ENCODING);
        into_stream(Framing::Chunked(Chunked::new(wire, remainder)))
    } else if let Some(raw) = content_lengths.first() {
        let Some(total) = parse_content_length(raw) else {
            return Err(protocol(
                ProtocolErrorCode::BadCl,
                format!("HTTP/1.1 response has malformed Content-Length: {}", json_string(raw)),
                Some("RFC 9112 §6.2"),
            ));
        };
        into_stream(Framing::Length(LengthBody {
            wire,
            head: Some(remainder),
            consumed: 0,
            total,
            pending: None,
        }))
    } else {
        into_stream(Framing::UntilEof {
            wire,
            head: Some(remainder),
        })
    };
    Ok(RawResponse {
        status,
        status_text,
        headers,
        body,
    })
}

/// `WS_REJECT_BODY_CAP`.
const REJECTION_BODY_CAP: usize = 64 * 1024;

/// `readBoundedRejectBody`: the start of the body that came with a refused
/// upgrade, or what came of it before it broke off. The end of a body without
/// framing may never come, so it is not waited for.
pub(crate) async fn read_rejection_body(
    mut wire: Wire,
    transfer_encoding: Option<&str>,
    content_length: Option<&str>,
    remainder: Bytes,
) -> Bytes {
    let is_chunked = transfer_encoding
        .and_then(|value| value.rsplit(',').next())
        .is_some_and(|token| js_trim(token).to_lowercase() == "chunked");
    let mut body = BytesMut::new();
    let cap;
    if is_chunked {
        cap = REJECTION_BODY_CAP;
        let mut chunks = Chunked::new(wire, remainder);
        while body.len() < cap
            && let Ok(Some(chunk)) = chunks.next().await
        {
            body.extend_from_slice(&chunk);
        }
    } else if let Some(raw) = content_length {
        let length = parse_content_length(raw).unwrap_or(0);
        cap = usize::try_from(length).unwrap_or(usize::MAX).min(REJECTION_BODY_CAP);
        body.extend_from_slice(&remainder);
        while body.len() < cap
            && let Ok(Some(chunk)) = wire.read().await
        {
            body.extend_from_slice(&chunk);
        }
    } else {
        cap = REJECTION_BODY_CAP;
        body.extend_from_slice(&remainder);
    }
    body.truncate(cap);
    body.freeze()
}

enum Framing {
    Length(LengthBody),
    Chunked(Chunked),
    UntilEof { wire: Wire, head: Option<Bytes> },
}

impl Framing {
    async fn next(&mut self) -> Result<Option<Bytes>, HttpError> {
        match self {
            Self::Length(body) => body.next().await,
            Self::Chunked(body) => body.next().await,
            Self::UntilEof { wire, head } => {
                if let Some(head) = head.take().filter(|h| !h.is_empty()) {
                    return Ok(Some(head));
                }
                wire.read().await
            }
        }
    }
}

/// The body ends at its first failure or at its end; the stream is closed
/// as the framing is dropped.
fn into_stream(framing: Framing) -> BodyStream {
    Box::pin(stream::unfold(Some(framing), |state| async move {
        let mut framing = state?;
        match framing.next().await {
            Ok(Some(chunk)) => Some((Ok(chunk), Some(framing))),
            Ok(None) => None,
            Err(error) => Some((Err(error), None)),
        }
    }))
}

/// `lengthBody`.
struct LengthBody {
    wire: Wire,
    head: Option<Bytes>,
    consumed: u64,
    total: u64,
    /// The failure that follows the bytes up to the boundary.
    pending: Option<HttpError>,
}

impl LengthBody {
    async fn next(&mut self) -> Result<Option<Bytes>, HttpError> {
        if let Some(error) = self.pending.take() {
            return Err(error);
        }
        if let Some(head) = self.head.take() {
            let len = head.len() as u64;
            if len > self.total {
                return Err(protocol(
                    ProtocolErrorCode::TrailingBodyBytes,
                    format!(
                        "trailing bytes after Content-Length boundary ({} extra in head)",
                        len - self.total
                    ),
                    None,
                ));
            }
            if len > 0 {
                self.consumed += len;
                return Ok(Some(head));
            }
        }
        if self.consumed >= self.total {
            return Ok(None);
        }
        let Some(chunk) = self.wire.read().await? else {
            return Err(protocol(
                ProtocolErrorCode::Eof,
                format!("upstream EOF after {}/{} body bytes", self.consumed, self.total),
                None,
            ));
        };
        let remain = self.total - self.consumed;
        let len = chunk.len() as u64;
        if len <= remain {
            self.consumed += len;
            return Ok(Some(chunk));
        }
        self.consumed += remain;
        self.pending = Some(protocol(
            ProtocolErrorCode::TrailingBodyBytes,
            format!("trailing bytes after Content-Length boundary ({} extra)", len - remain),
            None,
        ));
        Ok(Some(chunk.slice(..remain as usize)))
    }
}

#[derive(Clone, Copy)]
enum ChunkState {
    Size,
    Data,
    AfterDataCrlf,
    Trailers,
    Done,
}

/// `decodeChunked`.
struct Chunked {
    wire: Wire,
    buf: BytesMut,
    scan_from: usize,
    state: ChunkState,
    need: u64,
    trailer_bytes_seen: usize,
}

impl Chunked {
    fn new(wire: Wire, head: Bytes) -> Self {
        Self {
            wire,
            buf: BytesMut::from(head),
            scan_from: 0,
            state: ChunkState::Size,
            need: 0,
            trailer_bytes_seen: 0,
        }
    }

    async fn read_more(&mut self, eof_message: &'static str) -> Result<(), HttpError> {
        match self.wire.read().await? {
            Some(chunk) => {
                self.buf.extend_from_slice(&chunk);
                Ok(())
            }
            None => Err(protocol(ProtocolErrorCode::Eof, eof_message, None)),
        }
    }

    fn size_line_too_long() -> HttpError {
        protocol(
            ProtocolErrorCode::ChunkTooLong,
            format!("chunked: size line exceeded {MAX_CHUNK_SIZE_LINE} bytes"),
            None,
        )
    }

    fn trailers_too_long() -> HttpError {
        protocol(
            ProtocolErrorCode::TrailersTooLong,
            format!("chunked: trailers exceeded {MAX_TRAILERS_BYTES} bytes"),
            None,
        )
    }

    async fn next(&mut self) -> Result<Option<Bytes>, HttpError> {
        loop {
            match self.state {
                ChunkState::Size => {
                    let Some(idx) = find_crlf_from(&self.buf, self.scan_from) else {
                        if self.buf.len() > MAX_CHUNK_SIZE_LINE {
                            return Err(Self::size_line_too_long());
                        }
                        self.scan_from = self.buf.len().saturating_sub(1);
                        self.read_more("chunked: EOF in size").await?;
                        continue;
                    };
                    if idx > MAX_CHUNK_SIZE_LINE {
                        return Err(Self::size_line_too_long());
                    }
                    let size_line = text_decode(&self.buf[..idx]);
                    let hex = js_trim(size_line.split(';').next().unwrap_or_default());
                    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(protocol(
                            ProtocolErrorCode::ChunkBadSize,
                            format!("chunked: bad size line {}", json_string(&size_line)),
                            None,
                        ));
                    }
                    if hex.len() > 16 {
                        return Err(protocol(
                            ProtocolErrorCode::ChunkBadSize,
                            "chunked: size line exceeds 64-bit chunk size",
                            None,
                        ));
                    }
                    self.need = u64::from_str_radix(hex, 16).expect("at most 16 hex digits");
                    self.buf.advance(idx + 2);
                    self.scan_from = 0;
                    self.state = if self.need == 0 {
                        ChunkState::Trailers
                    } else {
                        ChunkState::Data
                    };
                }
                ChunkState::Data => {
                    if self.buf.is_empty() {
                        self.read_more("chunked: EOF mid-data").await?;
                        continue;
                    }
                    let take = self.buf.len().min(usize::try_from(self.need).unwrap_or(usize::MAX));
                    let chunk = self.buf.split_to(take).freeze();
                    self.need -= take as u64;
                    if self.need == 0 {
                        self.state = ChunkState::AfterDataCrlf;
                    }
                    return Ok(Some(chunk));
                }
                ChunkState::AfterDataCrlf => {
                    while self.buf.len() < 2 {
                        self.read_more("chunked: EOF before CRLF after data").await?;
                    }
                    if &self.buf[..2] != b"\r\n" {
                        return Err(protocol(
                            ProtocolErrorCode::ChunkBadSize,
                            "chunked: missing CRLF after data",
                            None,
                        ));
                    }
                    self.buf.advance(2);
                    self.scan_from = 0;
                    self.state = ChunkState::Size;
                }
                ChunkState::Trailers => {
                    let Some(idx) = find_crlf_from(&self.buf, self.scan_from) else {
                        if self.trailer_bytes_seen + self.buf.len() > MAX_TRAILERS_BYTES {
                            return Err(Self::trailers_too_long());
                        }
                        self.scan_from = self.buf.len().saturating_sub(1);
                        self.read_more("chunked: EOF in trailers").await?;
                        continue;
                    };
                    if idx == 0 {
                        self.state = ChunkState::Done;
                        return Ok(None);
                    }
                    self.trailer_bytes_seen += idx + 2;
                    if self.trailer_bytes_seen > MAX_TRAILERS_BYTES {
                        return Err(Self::trailers_too_long());
                    }
                    self.buf.advance(idx + 2);
                    self.scan_from = 0;
                }
                ChunkState::Done => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{match_status_line, parse_content_length};

    #[test]
    fn status_line_grammar() {
        assert_eq!(match_status_line("HTTP/1.1 200 OK"), Some((200, "OK")));
        assert_eq!(match_status_line("HTTP/1.0 404 "), Some((404, "")));
        assert_eq!(match_status_line("HTTP/1.1 999 \u{1}x"), Some((999, "\u{1}x")));
        assert_eq!(match_status_line("HTTP/1.1 200"), None);
        assert_eq!(match_status_line("HTTP/1.1 200 \x0bOK"), None);
        assert_eq!(match_status_line("HTTP/1.1 2000 OK"), None);
    }

    #[test]
    fn content_length_round_trips_as_a_double() {
        assert_eq!(parse_content_length("0"), Some(0));
        assert_eq!(parse_content_length("9007199254740992"), Some(9_007_199_254_740_992));
        assert_eq!(parse_content_length("9007199254740994"), Some(9_007_199_254_740_994));
        assert_eq!(parse_content_length("9007199254740993"), None);
        assert_eq!(parse_content_length("100000000000000000000"), Some(u64::MAX));
        assert_eq!(parse_content_length("1000000000000000000000"), None);
        assert_eq!(parse_content_length("007"), None);
    }
}
