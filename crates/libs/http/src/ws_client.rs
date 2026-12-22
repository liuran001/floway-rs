//! `wsConnectOnStream` from `ws-upgrade.ts`: a WebSocket client that sends and
//! receives whole messages.
//!
//! A task of its own reads the frames, so pings are answered and a close is
//! noticed while nobody waits for a message. A send that is dropped halfway
//! ends the connection, whose peer waits for the rest of the message.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf, split};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::body::RequestBody;
use crate::error::{HttpError, ProtocolErrorCode};
use crate::fetch::BoxFuture;
use crate::io::BoxedIo;
use crate::ws::{
    Answer, READ_CAPACITY, RandomSource, WS_CLOSE_NORMAL, WsUpgradeOptions, bad_headers, encode_frame, rejection,
    try_parse_frame_header, upgrade,
};

/// `WS_OUTBOUND_FRAGMENT_BYTES`: well under what upstreams take in one frame,
/// such as the 1 MiB fragments Codex sends.
const FRAGMENT_BYTES: usize = 256 * 1024;
const CLOSE_REASON_BYTES: usize = 123;
/// A peer that no longer reads does not hold a closed socket open for longer.
const CLOSE_DEADLINE: Duration = Duration::from_secs(10);

// RFC 6455 §7.4.1. 1005 and 1006 are never sent.
const CLOSE_PROTOCOL_ERROR: u16 = 1002;
const CLOSE_NO_STATUS: u16 = 1005;
const CLOSE_ABNORMAL: u16 = 1006;
const CLOSE_INVALID_PAYLOAD: u16 = 1007;
const CLOSE_MESSAGE_TOO_LARGE: u16 = 1009;
const CLOSE_INTERNAL_ERROR: u16 = 1011;

const TEXT: u8 = 0x1;
const BINARY: u8 = 0x2;
const CLOSE: u8 = 0x8;
const PING: u8 = 0x9;
const PONG: u8 = 0xa;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketMessage {
    Text(String),
    Binary(Bytes),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSocketCloseInfo {
    pub code: u16,
    pub reason: String,
    pub was_clean: bool,
}

/// How a connection ended.
struct Ending {
    info: WebSocketCloseInfo,
    /// For the reader, which then gets no messages that still wait for it.
    error: Option<Box<HttpError>>,
    is_failure: bool,
    /// Whether the peer is told, with this code and reason.
    farewell: Option<(u16, String)>,
}

impl Ending {
    fn closed_here(code: u16, reason: &str) -> Self {
        Self {
            info: WebSocketCloseInfo {
                code,
                reason: reason.to_owned(),
                was_clean: true,
            },
            error: None,
            is_failure: false,
            farewell: Some((code, reason.to_owned())),
        }
    }

    fn closed_by_peer(code: u16, reason: String) -> Self {
        Self {
            info: WebSocketCloseInfo {
                code,
                reason,
                was_clean: true,
            },
            error: None,
            is_failure: false,
            farewell: Some((WS_CLOSE_NORMAL, String::new())),
        }
    }

    fn eof() -> Self {
        Self {
            info: WebSocketCloseInfo {
                code: CLOSE_ABNORMAL,
                reason: "unexpected EOF".to_owned(),
                was_clean: false,
            },
            error: None,
            is_failure: false,
            farewell: None,
        }
    }

    /// The peer broke the protocol, and is told so.
    fn violation(code: u16, farewell: String, error: HttpError) -> Self {
        Self {
            info: WebSocketCloseInfo {
                code,
                reason: error.to_string(),
                was_clean: false,
            },
            error: Some(Box::new(error)),
            is_failure: true,
            farewell: Some((code, farewell)),
        }
    }

    fn aborted(reason: &str) -> Self {
        Self {
            info: WebSocketCloseInfo {
                code: CLOSE_INTERNAL_ERROR,
                reason: reason.to_owned(),
                was_clean: false,
            },
            error: Some(Box::new(HttpError::Local(reason.to_owned()))),
            is_failure: true,
            farewell: None,
        }
    }
}

impl From<HttpError> for Ending {
    fn from(error: HttpError) -> Self {
        let code = match &error {
            HttpError::Protocol { code, .. } => *code,
            _ => {
                return Self {
                    info: WebSocketCloseInfo {
                        code: CLOSE_ABNORMAL,
                        reason: error.to_string(),
                        was_clean: false,
                    },
                    error: Some(Box::new(error)),
                    is_failure: true,
                    farewell: None,
                };
            }
        };
        let close_code = match code {
            ProtocolErrorCode::WsMessageTooLarge => CLOSE_MESSAGE_TOO_LARGE,
            _ => CLOSE_PROTOCOL_ERROR,
        };
        let mut ending = Self::violation(close_code, error.to_string(), error);
        if code == ProtocolErrorCode::Eof {
            ending.farewell = None;
        }
        ending
    }
}

/// `encodeClosePayload`: control frames hold 125 bytes, two of them the code.
fn close_payload(code: u16, reason: &str) -> Vec<u8> {
    let reason = &reason[..reason.floor_char_boundary(CLOSE_REASON_BYTES)];
    [&code.to_be_bytes(), reason.as_bytes()].concat()
}

/// `parseClosePayload`.
fn read_close_payload(payload: &[u8]) -> Ending {
    let (code, reason) = match payload {
        [] => return Ending::closed_by_peer(CLOSE_NO_STATUS, String::new()),
        [_] => {
            let error = bad_headers(
                "WS close frame payload MUST be 0 or ≥ 2 bytes (RFC 6455 §5.5.1)".to_owned(),
                Some("RFC 6455 §5.5.1"),
            );
            return Ending::violation(CLOSE_PROTOCOL_ERROR, error.to_string(), error);
        }
        [high, low, reason @ ..] => (u16::from_be_bytes([*high, *low]), reason),
    };
    if !matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
        let error = bad_headers(
            format!("WS close frame has invalid status code {code}"),
            Some("RFC 6455 §7.4.1"),
        );
        return Ending::violation(CLOSE_PROTOCOL_ERROR, error.to_string(), error);
    }
    match std::str::from_utf8(reason) {
        Ok(reason) => Ending::closed_by_peer(code, without_byte_order_mark(reason.to_owned())),
        Err(_) => {
            let error = bad_headers(
                "WS close frame reason contains invalid UTF-8".to_owned(),
                Some("RFC 6455 §5.5.1"),
            );
            Ending::violation(CLOSE_INVALID_PAYLOAD, error.to_string(), error)
        }
    }
}

/// As `TextDecoder` reads a text.
fn without_byte_order_mark(mut text: String) -> String {
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    text
}

struct FrameWriter {
    io: WriteHalf<BoxedIo>,
    frame: BytesMut,
    /// Whether the last frame may not have gone out whole.
    is_torn: bool,
}

impl FrameWriter {
    async fn write(&mut self, random: &dyn RandomSource, opcode: u8, fin: bool, payload: &[u8]) -> std::io::Result<()> {
        self.frame.clear();
        encode_frame(&mut self.frame, random, opcode, fin, payload);
        self.is_torn = true;
        self.io.write_all(&self.frame).await?;
        self.io.flush().await?;
        self.is_torn = false;
        Ok(())
    }
}

struct Shared {
    random: Arc<dyn RandomSource>,
    /// Gone once the connection has ended.
    writer: AsyncMutex<Option<FrameWriter>>,
    ending: Mutex<Option<Ending>>,
    ended: CancellationToken,
}

impl Shared {
    /// Only the first ending counts.
    fn end(&self, ending: Ending) {
        let mut slot = self.ending.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(ending);
            drop(slot);
            self.ended.cancel();
        }
    }

    fn with_ending<T>(&self, read: impl FnOnce(&mut Ending) -> T) -> Option<T> {
        let mut slot = self.ending.lock().unwrap_or_else(PoisonError::into_inner);
        slot.as_mut().map(read)
    }

    async fn write_frame(&self, opcode: u8, fin: bool, payload: &[u8]) -> Result<(), HttpError> {
        let mut writer = self.writer.lock().await;
        let writer = writer.as_mut().ok_or_else(closed)?;
        writer
            .write(&*self.random, opcode, fin, payload)
            .await
            .map_err(HttpError::from_io)
    }

    async fn send_frame(&self, opcode: u8, fin: bool, payload: &[u8]) -> Result<(), HttpError> {
        tokio::select! {
            biased;
            () = self.ended.cancelled() => Err(closed()),
            sent = self.write_frame(opcode, fin, payload) => sent,
        }
    }

    /// Says goodbye if there is a word left to say, and closes the socket.
    async fn tear_down(&self) {
        let Some(mut writer) = self.writer.lock().await.take() else {
            return;
        };
        let ending = self.with_ending(|ending| (ending.farewell.take(), ending.is_failure));
        let (farewell, is_failure) = ending.unwrap_or_default();
        let part = async {
            if let Some((code, reason)) = farewell
                && !writer.is_torn
            {
                let payload = close_payload(code, &reason);
                writer.write(&*self.random, CLOSE, true, &payload).await?;
            }
            match is_failure {
                true => Ok(()),
                false => writer.io.shutdown().await,
            }
        };
        // The peer may be gone already.
        let _ = tokio::time::timeout(CLOSE_DEADLINE, part).await;
    }
}

fn closed() -> HttpError {
    HttpError::Local("WebSocket connection is closed".to_owned())
}

/// The frames a server sends, as messages.
struct Inbound<'s> {
    shared: &'s Shared,
    io: ReadHalf<BoxedIo>,
    buffer: BytesMut,
    /// The kind of the message in progress.
    opcode: Option<u8>,
    message: BytesMut,
    /// How much of the text in progress is known to be UTF-8.
    checked: usize,
}

impl Inbound<'_> {
    /// Reads more into the buffer; `false` at the end of the stream.
    async fn fill(&mut self) -> Result<bool, HttpError> {
        self.buffer.reserve(READ_CAPACITY);
        let read = self.io.read_buf(&mut self.buffer).await.map_err(HttpError::from_io)?;
        Ok(read > 0)
    }

    async fn next(&mut self) -> Result<WebSocketMessage, Ending> {
        loop {
            let Some(header) = try_parse_frame_header(&self.buffer)? else {
                if !self.fill().await? {
                    return Err(Ending::eof());
                }
                continue;
            };
            header.check(self.opcode.map(|opcode| (opcode, self.message.len())))?;
            if header.is_control() {
                let total = header.header_len + header.payload_len;
                while self.buffer.len() < total {
                    if !self.fill().await? {
                        let message = format!("WS frame: unexpected EOF after {}/{total} bytes", self.buffer.len());
                        return Err(HttpError::protocol(ProtocolErrorCode::Eof, message, None).into());
                    }
                }
                self.buffer.advance(header.header_len);
                let payload = self.buffer.split_to(header.payload_len);
                match header.opcode {
                    CLOSE => return Err(read_close_payload(&payload)),
                    // A peer that is gone shows on the next read.
                    PING => drop(self.shared.write_frame(PONG, true, &payload).await),
                    _ => {}
                }
                continue;
            }
            let opcode = *self.opcode.get_or_insert(header.opcode);
            self.buffer.advance(header.header_len);
            self.payload(opcode, header.payload_len, header.fin).await?;
            if !header.fin {
                continue;
            }
            self.opcode = None;
            let message = self.message.split();
            if opcode == BINARY {
                return Ok(WebSocketMessage::Binary(message.freeze()));
            }
            self.checked = 0;
            let text = String::from_utf8(message.into()).map_err(|_| invalid_text())?;
            return Ok(WebSocketMessage::Text(without_byte_order_mark(text)));
        }
    }

    async fn payload(&mut self, opcode: u8, length: usize, fin: bool) -> Result<(), Ending> {
        let mut remaining = length;
        while remaining > 0 {
            if self.buffer.is_empty() && !self.fill().await? {
                let message = format!("WS frame: unexpected EOF with {remaining} payload bytes remaining");
                return Err(HttpError::protocol(ProtocolErrorCode::Eof, message, None).into());
            }
            let chunk = self.buffer.split_to(remaining.min(self.buffer.len()));
            remaining -= chunk.len();
            self.message.unsplit(chunk);
            // RFC 6455 §8.1: a text that went wrong fails before it is whole.
            if opcode == TEXT {
                match std::str::from_utf8(&self.message[self.checked..]) {
                    Ok(_) => self.checked = self.message.len(),
                    Err(error) if error.error_len().is_none() && !(fin && remaining == 0) => {
                        self.checked += error.valid_up_to();
                    }
                    Err(_) => return Err(invalid_text()),
                }
            }
        }
        Ok(())
    }
}

fn invalid_text() -> Ending {
    let error = bad_headers(
        "WS frame: text message contains invalid UTF-8".to_owned(),
        Some("RFC 6455 §8.1"),
    );
    Ending::violation(CLOSE_INVALID_PAYLOAD, "invalid UTF-8".to_owned(), error)
}

/// Ends the connection if a message was begun and not finished.
struct Unfinished<'s> {
    shared: &'s Shared,
    is_begun: bool,
}

impl Unfinished<'_> {
    async fn fragment(&mut self, payload: &[u8], fin: bool) -> Result<(), HttpError> {
        let opcode = if self.is_begun { 0x0 } else { TEXT };
        self.is_begun = true;
        self.shared.send_frame(opcode, fin, payload).await?;
        self.is_begun = !fin;
        Ok(())
    }

    async fn text(&mut self, body: RequestBody) -> Result<(), HttpError> {
        let mut chunks = match body {
            RequestBody::Bytes(bytes) => futures_util::stream::iter([Ok(bytes)]).boxed(),
            RequestBody::Replayable(body) => body.open(),
        };
        // What came last is held back, as it may be the end of the message.
        let mut held = BytesMut::new();
        while let Some(chunk) = chunks.next().await {
            let mut chunk = chunk?;
            while held.len() + chunk.len() > FRAGMENT_BYTES {
                let taken = chunk.split_to(FRAGMENT_BYTES - held.len());
                if held.is_empty() {
                    self.fragment(&taken, false).await?;
                } else {
                    held.extend_from_slice(&taken);
                    self.fragment(&held, false).await?;
                    held.clear();
                }
            }
            held.extend_from_slice(&chunk);
        }
        self.fragment(&held, true).await
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if self.is_begun {
            self.shared.end(Ending::aborted("WebSocket aborted"));
        }
    }
}

/// `WebSocketClientConnection`. Dropping it closes the connection.
pub struct WebSocketConnection {
    response_headers: Vec<(String, String)>,
    shared: Arc<Shared>,
    inbox: AsyncMutex<mpsc::Receiver<WebSocketMessage>>,
    sending: AsyncMutex<()>,
}

impl std::fmt::Debug for WebSocketConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocketConnection")
            .field("close_info", &self.close_info())
            .finish_non_exhaustive()
    }
}

impl WebSocketConnection {
    /// The headers that came with `101 Switching Protocols`.
    pub fn response_headers(&self) -> &[(String, String)] {
        &self.response_headers
    }

    /// The next message, or `None` once the connection has closed.
    pub async fn recv(&self) -> Result<Option<WebSocketMessage>, HttpError> {
        let mut inbox = self.inbox.lock().await;
        if !self.shared.ended.is_cancelled() {
            tokio::select! {
                biased;
                () = self.shared.ended.cancelled() => {}
                message = inbox.recv() => {
                    if message.is_some() {
                        return Ok(message);
                    }
                }
            }
        }
        let failure = |ending: &mut Ending| {
            ending
                .is_failure
                .then(|| ending.error.take().map_or_else(closed, |error| *error))
        };
        match self.shared.with_ending(failure).flatten() {
            Some(error) => Err(error),
            None => Ok(inbox.recv().await),
        }
    }

    pub async fn send_text(&self, body: RequestBody) -> Result<(), HttpError> {
        let _turn = self.sending.lock().await;
        if !self.is_open() {
            return Err(closed());
        }
        let mut message = Unfinished {
            shared: &self.shared,
            is_begun: false,
        };
        message.text(body).await
    }

    pub fn is_open(&self) -> bool {
        !self.shared.ended.is_cancelled()
    }

    pub fn close_info(&self) -> Option<WebSocketCloseInfo> {
        self.shared.with_ending(|ending| ending.info.clone())
    }

    /// Closes the connection. The peer hears of it in the background.
    pub fn close(&self, code: u16, reason: &str) {
        self.shared.end(Ending::closed_here(code, reason));
    }

    /// Ends the connection without a word to the peer.
    pub fn abort(&self, reason: &str) {
        self.shared.end(Ending::aborted(reason));
    }
}

impl Drop for WebSocketConnection {
    fn drop(&mut self) {
        self.close(WS_CLOSE_NORMAL, "");
    }
}

/// `WebSocketDialer`.
pub trait WebSocketDialer: Send + Sync {
    /// Opens a connection to a `ws:` or `wss:` URL.
    fn connect(
        &self,
        url: String,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<WebSocketConnection, HttpError>>;
}

async fn run(shared: Arc<Shared>, io: ReadHalf<BoxedIo>, buffer: BytesMut, inbox: mpsc::Sender<WebSocketMessage>) {
    let receive = async {
        let mut inbound = Inbound {
            shared: &shared,
            io,
            buffer,
            opcode: None,
            message: BytesMut::new(),
            checked: 0,
        };
        loop {
            // A reader that lags behind stops the peer.
            let Ok(place) = inbox.reserve().await else { return };
            match inbound.next().await {
                Ok(message) => place.send(message),
                Err(ending) => return shared.end(ending),
            }
        }
    };
    tokio::select! {
        biased;
        () = shared.ended.cancelled() => {}
        () = receive => {}
    }
    drop(inbox);
    shared.tear_down().await;
}

/// `wsConnectOnStream`: upgrades a dialed stream. `prefix` goes ahead of the
/// request. Dropping the future ends the stream; the connection it returns
/// outlives the caller.
pub async fn ws_connect_on_stream(
    transport: BoxedIo,
    options: &WsUpgradeOptions,
    prefix: Option<Bytes>,
    random: Arc<dyn RandomSource>,
) -> Result<WebSocketConnection, HttpError> {
    let (response_headers, io, remainder) = match upgrade(transport, options, prefix, &*random).await? {
        Answer::Upgraded { headers, io, remainder } => (headers, io, remainder),
        Answer::Other {
            status,
            status_text,
            lines,
            wire,
            remainder,
        } => return Err(rejection(status, status_text, &lines, wire, remainder).await),
    };
    let (reader, writer) = split(io);
    let shared = Arc::new(Shared {
        random,
        writer: AsyncMutex::new(Some(FrameWriter {
            io: writer,
            frame: BytesMut::new(),
            is_torn: false,
        })),
        ending: Mutex::new(None),
        ended: CancellationToken::new(),
    });
    let (inbox, received) = mpsc::channel(1);
    tokio::spawn(run(shared.clone(), reader, BytesMut::from(remainder), inbox));
    Ok(WebSocketConnection {
        response_headers,
        shared,
        inbox: AsyncMutex::new(received),
        sending: AsyncMutex::new(()),
    })
}
