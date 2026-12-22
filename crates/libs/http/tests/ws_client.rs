//! `wsConnectOnStream`: the cases of `ws-upgrade_test.ts` over an in-memory
//! stream.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use bytes::Bytes;
use floway_http::{
    BodyStream, HttpError, ProtocolErrorCode, RandomSource, ReplayableBody, RequestBody, WebSocketCloseInfo,
    WebSocketConnection, WebSocketMessage, WsUpgradeOptions, ws_connect_on_stream,
};
use futures_util::{StreamExt, stream};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const FRAGMENT: usize = 256 * 1024;
const TEXT: u8 = 1;
const BINARY: u8 = 2;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

#[derive(Default)]
struct Counting(AtomicU8);

impl RandomSource for Counting {
    fn fill(&self, buf: &mut [u8]) {
        for byte in buf {
            *byte = self.0.fetch_add(7, Ordering::Relaxed);
        }
    }
}

/// A server that has read the upgrade request.
struct Server {
    io: DuplexStream,
    request: String,
}

type Connecting = JoinHandle<Result<WebSocketConnection, HttpError>>;

async fn dial(options: WsUpgradeOptions, prefix: Option<&'static str>) -> (Server, Connecting) {
    let (client, mut io) = duplex(8 * 1024 * 1024);
    let connecting = tokio::spawn(async move {
        let prefix = prefix.map(Bytes::from);
        ws_connect_on_stream(Box::new(client), &options, prefix, Arc::new(Counting::default())).await
    });
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(io.read_u8().await.unwrap());
    }
    let request = String::from_utf8(request).unwrap();
    (Server { io, request }, connecting)
}

fn options() -> WsUpgradeOptions {
    WsUpgradeOptions {
        host: "h".to_owned(),
        path: "/ws".to_owned(),
        ..WsUpgradeOptions::default()
    }
}

impl Server {
    fn header(&self, name: &str) -> &str {
        let mut lines = self.request.lines().filter_map(|line| line.split_once(": "));
        lines.find(|(key, _)| *key == name).expect("the header is there").1
    }

    fn accept(&self) -> String {
        let key = format!(
            "{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11",
            self.header("Sec-WebSocket-Key")
        );
        base64(&Sha1::digest(key))
    }

    async fn respond(&mut self, bytes: impl AsRef<[u8]>) {
        self.io.write_all(bytes.as_ref()).await.unwrap();
    }

    async fn upgrade(&mut self, more: &str) {
        let head = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{more}\r\n",
            self.accept()
        );
        self.respond(head).await;
    }

    async fn send(&mut self, opcode: u8, payload: &[u8], fin: bool) {
        assert!(payload.len() < 126);
        let head = [if fin { 0x80 } else { 0 } | opcode, payload.len() as u8];
        self.respond([&head, payload].concat()).await;
    }

    /// The next frame of the client: its kind, whether it is the last, and
    /// what it holds.
    async fn frame(&mut self) -> (u8, bool, Vec<u8>) {
        let read = async {
            let first = self.io.read_u8().await.unwrap();
            let second = self.io.read_u8().await.unwrap();
            assert_eq!(first & 0x70, 0);
            assert_ne!(second & 0x80, 0, "client frames are masked");
            let length = match second & 0x7f {
                126 => u64::from(self.io.read_u16().await.unwrap()),
                127 => self.io.read_u64().await.unwrap(),
                short => u64::from(short),
            };
            let mut mask = [0; 4];
            self.io.read_exact(&mut mask).await.unwrap();
            let mut payload = vec![0; length as usize];
            self.io.read_exact(&mut payload).await.unwrap();
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
            (first & 0x0f, first & 0x80 != 0, payload)
        };
        timeout(Duration::from_secs(5), read).await.expect("a frame comes")
    }

    async fn close_code(&mut self) -> u16 {
        let (opcode, _, payload) = self.frame().await;
        assert_eq!(opcode, CLOSE);
        u16::from_be_bytes([payload[0], payload[1]])
    }

    async fn at_eof(&mut self) -> bool {
        let read = timeout(Duration::from_secs(5), self.io.read_u8()).await;
        read.expect("the stream ends").is_err()
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bits: Vec<u8> = bytes
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |bit| byte >> bit & 1))
        .collect();
    let mut text: String = bits
        .chunks(6)
        .map(|six| {
            let value = (0..6).fold(0, |value, bit| value << 1 | six.get(bit).copied().unwrap_or(0));
            char::from(ALPHABET[usize::from(value)])
        })
        .collect();
    while !text.len().is_multiple_of(4) {
        text.push('=');
    }
    text
}

async fn connect() -> (Server, WebSocketConnection) {
    let (mut server, connecting) = dial(options(), None).await;
    server.upgrade("").await;
    (server, connecting.await.unwrap().unwrap())
}

fn text(text: &str) -> WebSocketMessage {
    WebSocketMessage::Text(text.to_owned())
}

fn body(text: impl Into<String>) -> RequestBody {
    RequestBody::Bytes(Bytes::from(text.into()))
}

struct Chunks(fn() -> BodyStream);

impl ReplayableBody for Chunks {
    fn content_length(&self) -> u64 {
        0
    }

    fn open(&self) -> BodyStream {
        (self.0)()
    }
}

fn streamed(open: fn() -> BodyStream) -> RequestBody {
    RequestBody::Replayable(Arc::new(Chunks(open)))
}

fn chunks(chunks: Vec<String>) -> Pin<Box<dyn stream::Stream<Item = Result<Bytes, HttpError>> + Send>> {
    stream::iter(chunks.into_iter().map(|chunk| Ok(Bytes::from(chunk)))).boxed()
}

fn protocol_code(error: &HttpError) -> ProtocolErrorCode {
    match error {
        HttpError::Protocol { code, .. } => *code,
        error => panic!("not a protocol error: {error:?}"),
    }
}

#[tokio::test]
async fn an_upgrade_sends_its_headers_and_keeps_the_answers() {
    let options = WsUpgradeOptions {
        host: "api.example.com".to_owned(),
        path: "/v1/responses?mode=ws".to_owned(),
        headers: vec![("Authorization".to_owned(), "Bearer sk-test".to_owned())],
        ..WsUpgradeOptions::default()
    };
    let (mut server, connecting) = dial(options, Some("PROXY-PREFIX:")).await;
    let request = "PROXY-PREFIX:GET /v1/responses?mode=ws HTTP/1.1\r\nHost: api.example.com\r\n";
    assert!(server.request.starts_with(request), "{}", server.request);
    assert_eq!(server.header("Authorization"), "Bearer sk-test");
    server
        .upgrade("Set-Cookie: a=1\r\nSet-Cookie: b=2\r\nx-codex-turn-state: sticky-1\r\n")
        .await;
    let connection = connecting.await.unwrap().unwrap();
    assert!(connection.is_open());
    let accept = server.accept();
    let headers = [
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", &accept),
        ("Set-Cookie", "a=1"),
        ("Set-Cookie", "b=2"),
        ("x-codex-turn-state", "sticky-1"),
    ];
    let headers = headers.map(|(name, value)| (name.to_owned(), value.to_owned()));
    assert_eq!(connection.response_headers(), headers);
}

#[tokio::test]
async fn a_refused_upgrade_keeps_the_answer() {
    let long = "x".repeat(70_000);
    let cases = [
        (
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 16\r\n\r\n{\"error\":\"limit\"}".to_owned(),
            429,
            "{\"error\":\"limit\"".to_owned(),
        ),
        (
            "HTTP/1.1 503 Service Unavailable\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
                .to_owned(),
            503,
            "hello world".to_owned(),
        ),
        (
            "HTTP/1.1 404 Not Found\r\nConnection: keep-alive\r\n\r\nnot-found".to_owned(),
            404,
            "not-found".to_owned(),
        ),
        (
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 05\r\n\r\nhello".to_owned(),
            400,
            String::new(),
        ),
        (
            format!("HTTP/1.1 500 Oops\r\nContent-Length: 70000\r\n\r\n{long}"),
            500,
            long[..65536].to_owned(),
        ),
    ];
    for (response, expected_status, expected_body) in cases {
        let (mut server, connecting) = dial(options(), None).await;
        server.respond(&response).await;
        let error = connecting.await.unwrap().unwrap_err();
        let HttpError::UpgradeRejected {
            status, headers, body, ..
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(*status, expected_status);
        assert_eq!(body, expected_body.as_bytes());
        if expected_status == 429 {
            assert_eq!(headers[0], ("Retry-After".to_owned(), "5".to_owned()));
            assert_eq!(
                error.to_string(),
                "WebSocket upgrade rejected with HTTP 429 Too Many Requests"
            );
        }
    }
}

#[tokio::test]
async fn messages_come_whole_and_go_out() {
    let (mut server, connection) = connect().await;
    // The rocket is split between two frames.
    let greeting = "hi 🚀!".as_bytes();
    server.send(TEXT, &greeting[..5], false).await;
    server.send(PING, b"mid", true).await;
    server.send(0, &greeting[5..], true).await;
    server.send(BINARY, &[1, 2, 3], true).await;
    server.send(TEXT, "\u{feff}{}".as_bytes(), true).await;
    server.send(TEXT, b"", true).await;
    assert_eq!(connection.recv().await.unwrap(), Some(text("hi 🚀!")));
    let binary = WebSocketMessage::Binary(Bytes::from_static(&[1, 2, 3]));
    assert_eq!(connection.recv().await.unwrap(), Some(binary));
    assert_eq!(connection.recv().await.unwrap(), Some(text("{}")));
    assert_eq!(connection.recv().await.unwrap(), Some(text("")));

    connection.send_text(body("hello")).await.unwrap();
    connection.send_text(body("")).await.unwrap();
    assert_eq!(server.frame().await, (PONG, true, b"mid".to_vec()));
    assert_eq!(server.frame().await, (TEXT, true, b"hello".to_vec()));
    assert_eq!(server.frame().await, (TEXT, true, Vec::new()));
}

#[tokio::test]
async fn long_messages_go_out_in_fragments() {
    let (mut server, connection) = connect().await;
    let split = streamed(|| {
        let whole = "a".repeat(FRAGMENT) + &"b".repeat(FRAGMENT);
        let (first, rest) = whole.split_at(100_000);
        let (second, third) = rest.split_at(200_000);
        chunks([first, second, third].map(str::to_owned).to_vec())
    });
    let whole = body("a".repeat(FRAGMENT) + &"b".repeat(FRAGMENT));
    for message in [split, whole] {
        connection.send_text(message).await.unwrap();
        assert_eq!(server.frame().await, (TEXT, false, vec![b'a'; FRAGMENT]));
        assert_eq!(server.frame().await, (0, true, vec![b'b'; FRAGMENT]));
    }
}

#[tokio::test]
async fn pings_are_answered_in_the_middle_of_a_message_nobody_reads() {
    let (mut server, connection) = connect().await;
    let (release, released) = oneshot::channel::<()>();
    let slow = Slow(std::sync::Mutex::new(Some(released)));
    let sending = async {
        connection
            .send_text(RequestBody::Replayable(Arc::new(slow)))
            .await
            .unwrap();
    };
    let serving = async {
        assert_eq!(server.frame().await, (TEXT, false, vec![b'1'; FRAGMENT]));
        server.send(PING, b"mid", true).await;
        assert_eq!(server.frame().await, (PONG, true, b"mid".to_vec()));
        release.send(()).unwrap();
        assert_eq!(server.frame().await, (0, true, b"5678".to_vec()));
    };
    tokio::join!(sending, serving);
}

/// The first fragment and a byte more, then the rest once it is let go.
struct Slow(std::sync::Mutex<Option<oneshot::Receiver<()>>>);

impl ReplayableBody for Slow {
    fn content_length(&self) -> u64 {
        0
    }

    fn open(&self) -> BodyStream {
        let released = self.0.lock().unwrap().take().unwrap();
        let first = stream::iter([Ok(Bytes::from("1".repeat(FRAGMENT) + "5"))]);
        let rest = stream::once(async move {
            released.await.map_err(|_| HttpError::Local("never".to_owned()))?;
            Ok(Bytes::from("678"))
        });
        first.chain(rest).boxed()
    }
}

#[tokio::test]
async fn a_text_that_is_not_utf_8_fails_before_it_is_whole() {
    let (mut server, connection) = connect().await;
    server.respond([0x81, 10, 0x61, 0x62, 0xf4]).await;
    server.respond([0x90]).await;
    let error = connection.recv().await.unwrap_err();
    assert_eq!(protocol_code(&error), ProtocolErrorCode::BadHeaders);
    assert_eq!(server.close_code().await, 1007);
    assert!(server.at_eof().await);
    assert_eq!(connection.close_info().unwrap().code, 1007);
    assert!(!connection.is_open());
    assert!(connection.recv().await.is_err());
    // A text that breaks off in the middle of a character.
    let (mut server, connection) = connect().await;
    server.send(TEXT, &[0x61, 0xf0, 0x9f], true).await;
    assert!(connection.recv().await.is_err());
    assert_eq!(server.close_code().await, 1007);
}

#[tokio::test]
async fn broken_frames_end_the_connection_with_their_code() {
    let too_long = (64 * 1024 * 1024u64 + 1).to_be_bytes();
    let cases: [(Vec<u8>, u16, &str); 6] = [
        (
            vec![0x88, 1, 3],
            1002,
            "WS close frame payload MUST be 0 or ≥ 2 bytes (RFC 6455 §5.5.1)",
        ),
        (
            vec![0x88, 2, 3, 0xed],
            1002,
            "WS close frame has invalid status code 1005",
        ),
        (
            vec![0x88, 4, 3, 0xe8, 0xff, 0xfe],
            1007,
            "WS close frame reason contains invalid UTF-8",
        ),
        (vec![0xa1, 0], 1002, "WS frame: non-zero reserved bits 0x20"),
        (
            vec![0x80, 0],
            1002,
            "WS frame: continuation frame with no message in progress",
        ),
        (
            [&[0x82, 127][..], &too_long].concat(),
            1009,
            "WS message exceeded 67108864 bytes across continuation frames",
        ),
    ];
    for (bytes, code, message) in cases {
        let (mut server, connection) = connect().await;
        server.respond(&bytes).await;
        assert_eq!(connection.recv().await.unwrap_err().to_string(), message);
        assert_eq!(server.close_code().await, code);
        let info = WebSocketCloseInfo {
            code,
            reason: message.to_owned(),
            was_clean: false,
        };
        assert_eq!(connection.close_info(), Some(info));
    }
}

#[tokio::test]
async fn closing_tells_the_peer_once() {
    let (mut server, connection) = connect().await;
    connection.close(1000, &"é".repeat(100));
    connection.close(1000, "second");
    let (opcode, _, payload) = server.frame().await;
    assert_eq!(opcode, CLOSE);
    assert_eq!(payload, [&[0x03, 0xe8][..], "é".repeat(61).as_bytes()].concat());
    assert!(server.at_eof().await);
    assert!(!connection.is_open());
    assert_eq!(connection.recv().await.unwrap(), None);
    let error = connection.send_text(body("late")).await.unwrap_err();
    assert_eq!(error.to_string(), "WebSocket connection is closed");

    let (mut server, connection) = connect().await;
    drop(connection);
    assert_eq!(server.close_code().await, 1000);
    assert!(server.at_eof().await);
}

#[tokio::test]
async fn the_peers_close_is_kept_after_its_last_messages() {
    let (mut server, connection) = connect().await;
    server.send(TEXT, b"last", true).await;
    server.send(CLOSE, b"\x03\xf0policy", true).await;
    assert_eq!(connection.recv().await.unwrap(), Some(text("last")));
    assert_eq!(connection.recv().await.unwrap(), None);
    let info = WebSocketCloseInfo {
        code: 1008,
        reason: "policy".to_owned(),
        was_clean: true,
    };
    assert_eq!(connection.close_info(), Some(info));
    assert_eq!(server.close_code().await, 1000);

    let (server, connection) = connect().await;
    drop(server);
    assert_eq!(connection.recv().await.unwrap(), None);
    let info = connection.close_info().unwrap();
    assert_eq!((info.code, info.was_clean), (1006, false));

    // An idle connection notices that its peer left.
    let (server, connection) = connect().await;
    drop(server);
    timeout(Duration::from_secs(5), async {
        while connection.is_open() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_message_that_stops_halfway_ends_the_connection() {
    // Dropped after a fragment went out.
    let (mut server, connection) = connect().await;
    let endless = streamed(|| {
        chunks(vec!["1".repeat(FRAGMENT) + "5"])
            .chain(stream::pending())
            .boxed()
    });
    {
        let sending = connection.send_text(endless);
        tokio::select! {
            _ = sending => panic!("the message never ends"),
            frame = server.frame() => assert!(!frame.1),
        }
    }
    assert!(!connection.is_open());
    assert!(!connection.close_info().unwrap().was_clean);
    assert!(server.at_eof().await);

    // A body that breaks off before anything went out harms nothing.
    let (mut server, connection) = connect().await;
    let broken = streamed(|| stream::iter([Err(HttpError::Local("gone".to_owned()))]).boxed());
    assert_eq!(connection.send_text(broken).await.unwrap_err().to_string(), "gone");
    assert!(connection.is_open());
    connection.send_text(body("next")).await.unwrap();
    assert_eq!(server.frame().await, (TEXT, true, b"next".to_vec()));
}
