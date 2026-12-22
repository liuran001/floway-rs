//! `ws-upgrade.ts`: the RFC 6455 client handshake over a dialed stream, its
//! frames, and `wsUpgradeAndFrame`, a binary tunnel that carries each write as
//! one masked binary frame and each received message as stream bytes. VLESS over
//! WebSocket rides on it. [`crate::ws_client`] has the message-level client.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes, BytesMut};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::io::poll_read_buf;

use crate::error::{HttpError, ProtocolErrorCode};
use crate::grammar::{forbidden_value_unit, is_token, js_trim, json_string, trim_ows};
use crate::io::BoxedIo;
use crate::parser::{HeadMessages, Wire, match_status_line, read_head_section, read_rejection_body};

/// Randomness for the handshake key and frame masks.
pub trait RandomSource: Send + Sync {
    fn fill(&self, buf: &mut [u8]);
}

/// RFC 6455 §1.3.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const WS_RESERVED_HEADER_NAMES: [&str; 6] = [
    "host",
    "upgrade",
    "connection",
    "sec-websocket-version",
    "sec-websocket-key",
    "sec-websocket-protocol",
];
const WS_SHORT_LEN_MAX: usize = 125;
const WS_16BIT_LEN_MAX: usize = 0xffff;
pub(crate) const WS_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
pub(crate) const WS_CLOSE_NORMAL: u16 = 1000;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
pub(crate) const READ_CAPACITY: usize = 64 * 1024;

const UPGRADE_HEAD: HeadMessages = HeadMessages {
    context: "WS upgrade response head",
    eof: |got| format!("WS upgrade: unexpected EOF before response head; got {got} bytes"),
    overflow: |cap| format!("WS upgrade response head exceeded {cap} bytes without a terminator"),
};

/// What the upgrade request carries.
#[derive(Clone, Debug, Default)]
pub struct WsUpgradeOptions {
    /// The `Host:` header: the virtual host the server expects.
    pub host: String,
    /// Resource path including any query string.
    pub path: String,
    /// Extra request headers; the handshake's own names are refused.
    pub headers: Vec<(String, String)>,
    /// `Sec-WebSocket-Protocol` offers.
    pub subprotocols: Vec<String>,
}

pub(crate) fn bad_headers(message: String, rfc: Option<&'static str>) -> HttpError {
    HttpError::protocol(ProtocolErrorCode::BadHeaders, message, rfc)
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The request head `sendUpgradeRequest` writes, after its checks.
fn upgrade_request(options: &WsUpgradeOptions, client_key: &str) -> Result<Vec<u8>, HttpError> {
    if options.path.is_empty() {
        return Err(bad_headers(
            "caller-supplied WS upgrade path is empty".into(),
            Some("RFC 9112 §3.2"),
        ));
    }
    if let Some(c) = options.path.chars().map(|c| c as u32).find(|&c| c < 0x21 || c == 0x7f) {
        return Err(bad_headers(
            format!("caller-supplied WS upgrade path contains a forbidden byte 0x{c:02x}"),
            Some("RFC 9112 §3.2"),
        ));
    }
    if let Some(c) = forbidden_value_unit(&options.host) {
        return Err(bad_headers(
            format!("caller-supplied WS upgrade Host contains a forbidden control byte 0x{c:02x}"),
            Some("RFC 9110 §7.2"),
        ));
    }
    let mut lines = vec![
        format!("GET {} HTTP/1.1", options.path),
        format!("Host: {}", options.host),
        "Upgrade: websocket".to_owned(),
        "Connection: Upgrade".to_owned(),
        format!("Sec-WebSocket-Key: {client_key}"),
        "Sec-WebSocket-Version: 13".to_owned(),
    ];
    if !options.subprotocols.is_empty() {
        lines.push(format!("Sec-WebSocket-Protocol: {}", options.subprotocols.join(", ")));
    }
    for (name, value) in &options.headers {
        if WS_RESERVED_HEADER_NAMES.contains(&name.to_lowercase().as_str()) {
            return Err(bad_headers(
                format!(
                    "caller cannot override reserved WebSocket upgrade header {}",
                    json_string(name)
                ),
                None,
            ));
        }
        if !is_token(name) {
            return Err(bad_headers(
                format!(
                    "caller-supplied WS upgrade header name is not a valid token: {}",
                    json_string(name)
                ),
                Some("RFC 9110 §5.6.2"),
            ));
        }
        if let Some(c) = forbidden_value_unit(value) {
            return Err(bad_headers(
                format!(
                    "caller-supplied WS upgrade header value for {} contains a forbidden control byte 0x{c:02x}",
                    json_string(name)
                ),
                Some("RFC 9110 §5.5"),
            ));
        }
        lines.push(format!("{name}: {value}"));
    }
    Ok(format!("{}\r\n\r\n", lines.join("\r\n")).into_bytes())
}

/// `parseUpgradeHeaders`: the header lines as they came.
fn parse_upgrade_headers(lines: &[String]) -> Result<Vec<(String, String)>, HttpError> {
    let parse = |line: &String| match line.split_once(':') {
        Some((name, value)) => Ok((name.to_owned(), trim_ows(value).to_owned())),
        None => Err(bad_headers(
            format!("WS upgrade: header line missing colon: {}", json_string(line)),
            Some("RFC 9112 §5"),
        )),
    };
    lines.iter().map(parse).collect()
}

/// The values of a header, joined.
fn joined_header(headers: &[(String, String)], wanted: &str) -> Option<String> {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(name, _)| name.to_lowercase() == wanted)
        .map(|(_, value)| value.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// `validateUpgradeResponse`.
fn validate_upgrade_response(
    headers: &[(String, String)],
    expected_accept: &str,
    offered: &[String],
) -> Result<(), HttpError> {
    let upgrade = joined_header(headers, "upgrade");
    if upgrade.as_ref().map(|upgrade| upgrade.to_lowercase()).as_deref() != Some("websocket") {
        return Err(bad_headers(
            format!(
                "WS upgrade: missing or wrong Upgrade header: {}",
                json_string(&upgrade.unwrap_or_default())
            ),
            Some("RFC 6455 §4.1"),
        ));
    }
    let connection = joined_header(headers, "connection").unwrap_or_default();
    if !connection
        .split(',')
        .any(|token| js_trim(token).to_lowercase() == "upgrade")
    {
        return Err(bad_headers(
            format!(
                "WS upgrade: Connection header missing Upgrade token: {}",
                json_string(&connection)
            ),
            Some("RFC 6455 §4.1"),
        ));
    }
    let accept = joined_header(headers, "sec-websocket-accept");
    if accept.as_deref() != Some(expected_accept) {
        return Err(bad_headers(
            format!(
                "WS upgrade: Sec-WebSocket-Accept mismatch (got {}, expected {})",
                json_string(&accept.unwrap_or_default()),
                json_string(expected_accept)
            ),
            Some("RFC 6455 §4.1"),
        ));
    }
    if let Some(selected) = joined_header(headers, "sec-websocket-protocol")
        && !offered.contains(&selected)
    {
        return Err(bad_headers(
            format!(
                "WS upgrade: server selected subprotocol {} not offered by client",
                json_string(&selected)
            ),
            Some("RFC 6455 §4.1"),
        ));
    }
    Ok(())
}

/// An answer to an upgrade request.
pub(crate) enum Answer {
    /// `101 Switching Protocols`, and what of the stream was read after it.
    Upgraded {
        headers: Vec<(String, String)>,
        io: BoxedIo,
        remainder: Bytes,
    },
    /// Any other response.
    Other {
        status: u16,
        status_text: String,
        lines: Vec<String>,
        wire: Wire,
        remainder: Bytes,
    },
}

/// `performUpgradeHandshake`. `prefix` goes ahead of the request.
pub(crate) async fn upgrade(
    mut transport: BoxedIo,
    options: &WsUpgradeOptions,
    prefix: Option<Bytes>,
    random: &dyn RandomSource,
) -> Result<Answer, HttpError> {
    // RFC 6455 §4.1: a fresh 16-byte key per upgrade.
    let mut key = [0u8; 16];
    random.fill(&mut key);
    let client_key = base64_encode(&key);
    let expected_accept = base64_encode(&Sha1::digest(format!("{client_key}{WS_GUID}").as_bytes()));

    let mut request = prefix.unwrap_or_default().to_vec();
    request.extend(upgrade_request(options, &client_key)?);
    transport.write_all(&request).await.map_err(HttpError::from_io)?;
    transport.flush().await.map_err(HttpError::from_io)?;

    let mut wire = Wire::new(transport);
    let (status_line, lines, remainder) = read_head_section(&mut wire, Bytes::new(), &UPGRADE_HEAD).await?;
    let Some((status, status_text)) = match_status_line(&status_line) else {
        return Err(HttpError::protocol(
            ProtocolErrorCode::BadStatusLine,
            format!("WS upgrade: bad status line {}", json_string(&status_line)),
            Some("RFC 9112 §4"),
        ));
    };
    if status != 101 {
        return Ok(Answer::Other {
            status,
            status_text: status_text.to_owned(),
            lines,
            wire,
            remainder,
        });
    }
    let headers = parse_upgrade_headers(&lines)?;
    validate_upgrade_response(&headers, &expected_accept, &options.subprotocols)?;
    Ok(Answer::Upgraded {
        headers,
        io: wire.into_io(),
        remainder,
    })
}

/// The rejection of an upgrade, with as much of its body as is at hand or
/// framed.
pub(crate) async fn rejection(
    status: u16,
    status_text: String,
    lines: &[String],
    wire: Wire,
    remainder: Bytes,
) -> HttpError {
    let headers = match parse_upgrade_headers(lines) {
        Ok(headers) => headers,
        Err(error) => return error,
    };
    let body = read_rejection_body(
        wire,
        joined_header(&headers, "transfer-encoding").as_deref(),
        joined_header(&headers, "content-length").as_deref(),
        remainder,
    )
    .await;
    HttpError::UpgradeRejected {
        status,
        status_text,
        headers,
        body,
    }
}

/// `wsUpgradeAndFrame`: handshake failures throw `HttpProtocolError`;
/// later failures surface on reads and writes of the returned stream.
pub async fn ws_upgrade_and_frame(
    transport: BoxedIo,
    options: &WsUpgradeOptions,
    random: Arc<dyn RandomSource>,
) -> Result<BoxedIo, HttpError> {
    let (io, remainder) = match upgrade(transport, options, None, &*random).await? {
        Answer::Upgraded { io, remainder, .. } => (io, remainder),
        Answer::Other {
            status, status_text, ..
        } => {
            return Err(HttpError::protocol(
                ProtocolErrorCode::BadStatusLine,
                format!("WS upgrade replied {status} {}", json_string(&status_text)),
                Some("RFC 6455 §4.1"),
            ));
        }
    };

    Ok(Box::new(WsTunnel {
        inner: io,
        random,
        inbound: BytesMut::from(remainder),
        message: BytesMut::new(),
        message_opcode: None,
        ready: BytesMut::new(),
        outbound: BytesMut::new(),
        state: TunnelState::Open,
        close_sent: false,
    }))
}

pub(crate) struct FrameHeader {
    pub(crate) fin: bool,
    pub(crate) opcode: u8,
    masked: bool,
    pub(crate) payload_len: usize,
    pub(crate) header_len: usize,
}

impl FrameHeader {
    pub(crate) fn is_control(&self) -> bool {
        matches!(self.opcode, 0x8..=0xa)
    }

    /// Whether the frame may come from a server and after the frames of
    /// `message`: the kind and size of the one in progress.
    pub(crate) fn check(&self, message: Option<(u8, usize)>) -> Result<(), HttpError> {
        if self.masked {
            return Err(bad_headers(
                "WS frame: server-to-client frame is masked (RFC 6455 §5.1)".into(),
                Some("RFC 6455 §5.1"),
            ));
        }
        if self.is_control() {
            return Ok(());
        }
        match self.opcode {
            0x0 if message.is_none() => {
                return Err(bad_headers(
                    "WS frame: continuation frame with no message in progress".into(),
                    Some("RFC 6455 §5.4"),
                ));
            }
            0x0 => {}
            0x1 | 0x2 if message.is_some() => {
                return Err(bad_headers(
                    format!(
                        "WS frame: new message (opcode {}) started while a previous message was in progress",
                        self.opcode
                    ),
                    Some("RFC 6455 §5.4"),
                ));
            }
            0x1 | 0x2 => {}
            opcode => {
                return Err(bad_headers(
                    format!("WS frame: reserved opcode 0x{opcode:x}"),
                    Some("RFC 6455 §5.2"),
                ));
            }
        }
        if message.map_or(0, |(_, size)| size) + self.payload_len > WS_MAX_MESSAGE_SIZE {
            return Err(HttpError::protocol(
                ProtocolErrorCode::WsMessageTooLarge,
                format!("WS message exceeded {WS_MAX_MESSAGE_SIZE} bytes across continuation frames"),
                None,
            ));
        }
        Ok(())
    }
}

/// `tryParseFrameHeader`: `None` until the whole header is buffered.
pub(crate) fn try_parse_frame_header(buf: &[u8]) -> Result<Option<FrameHeader>, HttpError> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    let rsv = buf[0] & 0x70;
    if rsv != 0 {
        return Err(bad_headers(
            format!("WS frame: non-zero reserved bits 0x{rsv:x}"),
            Some("RFC 6455 §5.2"),
        ));
    }
    let opcode = buf[0] & 0x0f;
    let masked = buf[1] & 0x80 != 0;
    let len7 = usize::from(buf[1] & 0x7f);
    let (payload_len, mut header_len) = if len7 <= WS_SHORT_LEN_MAX {
        (len7, 2)
    } else if len7 == 126 {
        if buf.len() < 4 {
            return Ok(None);
        }
        (usize::from(u16::from_be_bytes([buf[2], buf[3]])), 4)
    } else {
        if buf.len() < 10 {
            return Ok(None);
        }
        if buf[2] & 0x80 != 0 {
            return Err(bad_headers(
                "WS frame: 64-bit length with MSB set".into(),
                Some("RFC 6455 §5.2"),
            ));
        }
        // Accumulated as the TS code does, in doubles, so the message
        // prints the same number.
        let n = buf[2..10].iter().fold(0f64, |n, b| n * 256.0 + f64::from(*b));
        if n > MAX_SAFE_INTEGER {
            return Err(bad_headers(
                format!("WS frame: 64-bit length {n} is not a safe integer"),
                Some("RFC 6455 §5.2"),
            ));
        }
        (n as usize, 10)
    };
    if masked {
        header_len += 4;
    }
    if opcode >= 0x8 && payload_len > WS_SHORT_LEN_MAX {
        return Err(bad_headers(
            format!("WS frame: control frame opcode 0x{opcode:x} with payload length {payload_len}"),
            Some("RFC 6455 §5.5"),
        ));
    }
    if opcode >= 0x8 && !fin {
        return Err(bad_headers(
            format!("WS frame: control frame opcode 0x{opcode:x} with FIN=0"),
            Some("RFC 6455 §5.5"),
        ));
    }
    Ok(Some(FrameHeader {
        fin,
        opcode,
        masked,
        payload_len,
        header_len,
    }))
}

/// `writeFrame`: one masked frame with a fresh mask key.
pub(crate) fn encode_frame(out: &mut BytesMut, random: &dyn RandomSource, opcode: u8, fin: bool, payload: &[u8]) {
    let mut mask = [0u8; 4];
    random.fill(&mut mask);
    let len = payload.len();
    out.reserve(14 + len);
    out.extend_from_slice(&[if fin { 0x80 } else { 0 } | (opcode & 0x0f)]);
    if len <= WS_SHORT_LEN_MAX {
        out.extend_from_slice(&[0x80 | len as u8]);
    } else if len <= WS_16BIT_LEN_MAX {
        out.extend_from_slice(&[0x80 | 126]);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.extend_from_slice(&[0x80 | 127]);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    let start = out.len();
    out.extend_from_slice(payload);
    let key: [u8; 16] = std::array::from_fn(|i| mask[i & 3]);
    for block in out[start..].chunks_mut(key.len()) {
        for (byte, key) in block.iter_mut().zip(key) {
            *byte ^= key;
        }
    }
}

/// `encodeClosePayload` for the empty reasons this tunnel sends.
fn close_payload(code: u16) -> [u8; 2] {
    code.to_be_bytes()
}

enum TunnelState {
    Open,
    /// A close frame came in; ours goes out before the stream ends.
    Closing,
    Ended,
    Failed(Option<HttpError>),
}

/// `frameDuplexOnTransport`.
struct WsTunnel {
    inner: BoxedIo,
    random: Arc<dyn RandomSource>,
    inbound: BytesMut,
    /// Payload of the message being reassembled.
    message: BytesMut,
    message_opcode: Option<u8>,
    /// Whole messages not yet read.
    ready: BytesMut,
    /// Frames not yet written to `inner`.
    outbound: BytesMut,
    state: TunnelState,
    close_sent: bool,
}

impl WsTunnel {
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.outbound.is_empty() {
            let n = std::task::ready!(Pin::new(&mut self.inner).poll_write(cx, &self.outbound))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.outbound.advance(n);
        }
        Poll::Ready(Ok(()))
    }

    /// Send queued control frames from the read side. A write failure drops
    /// them, as the TS pump ignores a failed pong; a full transport keeps
    /// them queued with the waker registered.
    fn poll_send_best_effort(&mut self, cx: &mut Context<'_>) {
        if !self.outbound.is_empty() && matches!(self.poll_drain(cx), Poll::Ready(Err(_))) {
            self.outbound.clear();
        }
    }

    /// Read more transport bytes into `inbound`; `false` at EOF.
    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        self.inbound.reserve(READ_CAPACITY);
        let n = std::task::ready!(poll_read_buf(Pin::new(&mut self.inner), cx, &mut self.inbound))?;
        Poll::Ready(Ok(n > 0))
    }

    fn fail(&mut self, error: HttpError) -> Poll<io::Result<()>> {
        self.state = TunnelState::Failed(None);
        Poll::Ready(Err(error.into_io()))
    }

    /// Parse buffered frames until a whole message is ready, the stream
    /// ends, or more bytes are needed.
    fn poll_frames(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if !self.ready.is_empty() {
                return Poll::Ready(Ok(()));
            }
            let header = match try_parse_frame_header(&self.inbound) {
                Ok(header) => header,
                Err(error) => return self.fail(error),
            };
            let Some(header) = header else {
                if !std::task::ready!(self.poll_fill(cx))? {
                    // EOF between frames, or inside a header: the tunnel ends.
                    self.state = TunnelState::Ended;
                    return Poll::Ready(Ok(()));
                }
                continue;
            };
            let message = self.message_opcode.map(|opcode| (opcode, self.message.len()));
            if let Err(error) = header.check(message) {
                return self.fail(error);
            }
            if matches!(header.opcode, 0x1 | 0x2) {
                self.message_opcode = Some(header.opcode);
            }
            let total = header.header_len + header.payload_len;
            while self.inbound.len() < total {
                if !std::task::ready!(self.poll_fill(cx))? {
                    let message = format!("WS frame: unexpected EOF after {}/{total} bytes", self.inbound.len());
                    return self.fail(HttpError::protocol(ProtocolErrorCode::Eof, message, None));
                }
            }
            self.inbound.advance(header.header_len);
            let payload = self.inbound.split_to(header.payload_len);
            match header.opcode {
                0x8 => {
                    encode_frame(
                        &mut self.outbound,
                        &*self.random,
                        0x8,
                        true,
                        &close_payload(WS_CLOSE_NORMAL),
                    );
                    self.close_sent = true;
                    self.state = TunnelState::Closing;
                    return Poll::Ready(Ok(()));
                }
                0x9 => {
                    // The pong goes out as soon as the ping is read; a peer
                    // that is gone is not this read's failure.
                    encode_frame(&mut self.outbound, &*self.random, 0xa, true, &payload);
                    self.poll_send_best_effort(cx);
                }
                0xa => {}
                _ => {
                    self.message.unsplit(payload);
                    if header.fin {
                        self.message_opcode = None;
                        let message = self.message.split();
                        self.ready.unsplit(message);
                    }
                }
            }
        }
    }
}

impl AsyncRead for WsTunnel {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if !this.ready.is_empty() {
                let n = this.ready.len().min(buf.remaining());
                buf.put_slice(&this.ready[..n]);
                this.ready.advance(n);
                return Poll::Ready(Ok(()));
            }
            match &mut this.state {
                TunnelState::Open => {
                    // A pong the transport could not take yet goes out now.
                    this.poll_send_best_effort(cx);
                    std::task::ready!(this.poll_frames(cx))?;
                }
                TunnelState::Closing => {
                    // Our close frame goes out before the stream ends; the
                    // peer may already be gone.
                    if let Poll::Ready(result) = this.poll_drain(cx) {
                        drop(result);
                        this.outbound.clear();
                        this.state = TunnelState::Ended;
                    } else {
                        return Poll::Pending;
                    }
                }
                TunnelState::Ended => return Poll::Ready(Ok(())),
                TunnelState::Failed(error) => {
                    return Poll::Ready(Err(match error.take() {
                        Some(error) => error.into_io(),
                        None => io::Error::other("WebSocket tunnel failed"),
                    }));
                }
            }
        }
    }
}

impl AsyncWrite for WsTunnel {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        std::task::ready!(this.poll_drain(cx))?;
        encode_frame(&mut this.outbound, &*this.random, 0x2, true, data);
        // The frame is queued whole; a failure to send it surfaces on the
        // next write or flush.
        let _ = this.poll_drain(cx)?;
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.close_sent {
            this.close_sent = true;
            encode_frame(
                &mut this.outbound,
                &*this.random,
                0x8,
                true,
                &close_payload(WS_CLOSE_NORMAL),
            );
        }
        std::task::ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::base64_encode;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected);
        }
    }
}
