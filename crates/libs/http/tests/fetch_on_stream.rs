//! `fetch_on_stream` against vectors recorded from the TS `fetchOnStream`
//! with Node's content decoders (scripts/golden/http.mts).

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use floway_http::{
    BodyStream, HttpError, HttpRequest, ReplayableBody, RequestBody, StreamHead, fetch_on_stream, fetch_on_stream_with,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const VECTORS: &str = include_str!("fetch-on-stream.generated.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

struct Chunks {
    chunks: Vec<Bytes>,
    content_length: u64,
}

impl ReplayableBody for Chunks {
    fn content_length(&self) -> u64 {
        self.content_length
    }

    fn open(&self) -> BodyStream {
        Box::pin(futures_util::stream::iter(self.chunks.clone().into_iter().map(Ok)))
    }
}

fn request_from(case: &Value) -> HttpRequest {
    let headers = case["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().unwrap().to_owned(),
                pair[1].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let body = match &case["body"] {
        Value::Null => None,
        body if body.get("bytes").is_some() => Some(RequestBody::Bytes(Bytes::from(
            body["bytes"].as_str().unwrap().to_owned(),
        ))),
        body => Some(RequestBody::Replayable(Arc::new(Chunks {
            chunks: body["chunks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| Bytes::from(c.as_str().unwrap().to_owned()))
                .collect(),
            content_length: body["contentLength"].as_u64().unwrap(),
        }))),
    };
    HttpRequest {
        method: case["method"].as_str().unwrap().to_owned(),
        path: case["path"].as_str().unwrap().to_owned(),
        headers,
        body,
    }
}

/// A stream that answers each read with the next scripted chunk (as the
/// generator's readable enqueues them) and records every write.
struct ScriptedIo {
    reads: VecDeque<Vec<u8>>,
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl ScriptedIo {
    fn new(reads: Vec<Vec<u8>>) -> (Self, Arc<Mutex<Vec<Vec<u8>>>>) {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let io = Self {
            reads: reads.into_iter().filter(|r| !r.is_empty()).collect(),
            writes: writes.clone(),
        };
        (io, writes)
    }
}

impl AsyncRead for ScriptedIo {
    fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if let Some(mut chunk) = self.reads.pop_front() {
            let n = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..n]);
            if n < chunk.len() {
                self.reads.push_front(chunk.split_off(n));
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ScriptedIo {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.writes.lock().unwrap().push(buf.to_vec());
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The generator's deliveries: the reads a response arrives in.
fn deliver(raw: &[u8], delivery: &str) -> Vec<Vec<u8>> {
    match delivery {
        "whole" => vec![raw.to_vec()],
        "bytewise" => raw.iter().map(|b| vec![*b]).collect(),
        "head then rest" => {
            let end = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map_or(raw.len(), |at| at + 4);
            vec![raw[..end].to_vec(), raw[end..].to_vec()]
        }
        other => panic!("unknown delivery {other}"),
    }
}

fn error_parts(error: &HttpError) -> (String, Option<String>, String) {
    match error {
        HttpError::Protocol { code, message, .. } => {
            ("HttpProtocolError".into(), Some(code.as_str().into()), message.clone())
        }
        HttpError::Local(message) => ("Local".into(), None, message.clone()),
        other => (other.name().into(), None, other.to_string()),
    }
}

/// TS untagged `RangeError` / `TypeError` throws map to `HttpError::Local`.
fn assert_error_matches(name: &str, actual: &HttpError, expected: &Value, compare_message: bool) {
    let (kind, code, message) = error_parts(actual);
    let expected_name = expected["name"].as_str().unwrap();
    if kind == "Local" {
        assert!(
            matches!(expected_name, "RangeError" | "TypeError"),
            "{name}: Local vs {expected_name}"
        );
    } else {
        assert_eq!(kind, expected_name, "{name}: error class");
        assert_eq!(code.as_deref(), expected["code"].as_str(), "{name}: error code");
    }
    if compare_message {
        assert_eq!(message, expected["message"].as_str().unwrap(), "{name}: error message");
    }
}

#[tokio::test]
async fn request_bytes_match_fetch_on_stream() {
    let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    for case in vectors()["requests"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let (io, writes) = ScriptedIo::new(vec![ok.to_vec()]);
        let prefix = case["prefix"].as_str().map(|p| Bytes::from(p.to_owned()));
        let result = fetch_on_stream(Box::new(io), &request_from(case), prefix).await;
        match (result, case.get("error")) {
            (Ok(response), None) => {
                response.body.collect().await.unwrap();
                let writes = writes.lock().unwrap();
                assert_eq!(
                    hex(&writes.concat()),
                    case["written"].as_str().unwrap(),
                    "{name}: bytes"
                );
                let sizes: Vec<u64> = writes.iter().map(|w| w.len() as u64).collect();
                let expected: Vec<u64> = case["writes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|n| n.as_u64().unwrap())
                    .collect();
                assert_eq!(sizes, expected, "{name}: write boundaries");
            }
            (Err(error), Some(expected)) => assert_error_matches(name, &error, expected, true),
            (Ok(_), Some(expected)) => panic!("{name}: expected {expected}, got a response"),
            (Err(error), None) => panic!("{name}: unexpected error {error:?}"),
        }
    }
}

/// Bun's `fetch` on a dialed stream: the caller's lines keep their order and
/// case, Authorization included, and Bun's own lines and the body's length
/// follow them; a caller's Content-Length line keeps its slot.
#[tokio::test]
async fn bun_fetch_heads_keep_the_callers_lines_and_add_buns_behind() {
    let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    let bun = StreamHead::BunFetch {
        authority: "api.anthropic.com".to_owned(),
    };
    let caller = |extra: &[(&str, &str)]| {
        let mut headers: Vec<(String, String)> = [
            ("Accept", "application/json"),
            ("Authorization", "Bearer token"),
            ("Content-Type", "application/json"),
            ("User-Agent", "claude-cli/2.1.358 (external, cli)"),
            ("X-Dup", "1"),
            ("anthropic-beta", "a"),
            ("x-dup", "2"),
        ]
        .iter()
        .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
        .collect();
        headers.extend(extra.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())));
        headers
    };
    let cases = [
        (
            HttpRequest {
                method: "POST".to_owned(),
                path: "/v1/messages?beta=true".to_owned(),
                headers: caller(&[("Transfer-Encoding", "chunked")]),
                body: Some(RequestBody::Bytes(Bytes::from_static(b"{}"))),
            },
            "POST /v1/messages?beta=true HTTP/1.1\r\n\
             Accept: application/json\r\n\
             Authorization: Bearer token\r\n\
             Content-Type: application/json\r\n\
             User-Agent: claude-cli/2.1.358 (external, cli)\r\n\
             X-Dup: 1\r\n\
             anthropic-beta: a\r\n\
             x-dup: 2\r\n\
             Connection: keep-alive\r\n\
             Host: api.anthropic.com\r\n\
             Accept-Encoding: gzip, deflate, br, zstd\r\n\
             Content-Length: 2\r\n\r\n{}",
        ),
        (
            HttpRequest {
                method: "POST".to_owned(),
                path: "/v1/messages/count_tokens?beta=true".to_owned(),
                headers: caller(&[("content-length", "1"), ("x-after", "1"), ("Content-Length", "9")]),
                body: Some(RequestBody::Replayable(Arc::new(Chunks {
                    chunks: vec![Bytes::from_static(b"ab"), Bytes::from_static(b"c")],
                    content_length: 3,
                }))),
            },
            "POST /v1/messages/count_tokens?beta=true HTTP/1.1\r\n\
             Accept: application/json\r\n\
             Authorization: Bearer token\r\n\
             Content-Type: application/json\r\n\
             User-Agent: claude-cli/2.1.358 (external, cli)\r\n\
             X-Dup: 1\r\n\
             anthropic-beta: a\r\n\
             x-dup: 2\r\n\
             content-length: 3\r\n\
             x-after: 1\r\n\
             Connection: keep-alive\r\n\
             Host: api.anthropic.com\r\n\
             Accept-Encoding: gzip, deflate, br, zstd\r\n\r\nabc",
        ),
        (
            HttpRequest {
                method: "GET".to_owned(),
                path: "/v1/models".to_owned(),
                headers: vec![
                    ("Host".to_owned(), "api.anthropic.com".to_owned()),
                    ("Content-Length".to_owned(), "5".to_owned()),
                ],
                body: None,
            },
            "GET /v1/models HTTP/1.1\r\n\
             Host: api.anthropic.com\r\n\
             Connection: keep-alive\r\n\
             Accept-Encoding: gzip, deflate, br, zstd\r\n\r\n",
        ),
    ];
    for (request, expected) in cases {
        let (io, writes) = ScriptedIo::new(vec![ok.to_vec()]);
        let response = fetch_on_stream_with(Box::new(io), &request, None, &bun).await.unwrap();
        response.body.collect().await.unwrap();
        let written = writes.lock().unwrap().concat();
        assert_eq!(String::from_utf8(written).unwrap(), expected, "{}", request.path);
    }

    // The same request with fetchOnStream's own head, as before.
    let (io, writes) = ScriptedIo::new(vec![ok.to_vec()]);
    let request = HttpRequest {
        method: "GET".to_owned(),
        path: "/v1/models".to_owned(),
        headers: vec![("Host".to_owned(), "api.anthropic.com".to_owned())],
        body: None,
    };
    let response = fetch_on_stream_with(Box::new(io), &request, None, &StreamHead::FetchOnStream)
        .await
        .unwrap();
    response.body.collect().await.unwrap();
    let written = writes.lock().unwrap().concat();
    assert_eq!(
        String::from_utf8(written).unwrap(),
        "GET /v1/models HTTP/1.1\r\nHost: api.anthropic.com\r\nConnection: close\r\n\r\n"
    );
}

/// `[...new Headers(...)]`: names lower-cased and sorted, repeated lines
/// joined with ", ", except Set-Cookie, which stays one entry per line.
fn fetch_header_entries(headers: &http::HeaderMap) -> Vec<(String, String)> {
    let mut names: Vec<&str> = headers.keys().map(http::HeaderName::as_str).collect();
    names.sort_unstable();
    let mut out = Vec::new();
    for name in names {
        let values: Vec<String> = headers
            .get_all(name)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect();
        if name == "set-cookie" {
            out.extend(values.into_iter().map(|v| (name.to_owned(), v)));
        } else {
            out.push((name.to_owned(), values.join(", ")));
        }
    }
    out
}

#[tokio::test]
async fn responses_match_fetch_on_stream() {
    for case in vectors()["responses"].as_array().unwrap() {
        let name = &format!(
            "{} ({})",
            case["name"].as_str().unwrap(),
            case["delivery"].as_str().unwrap()
        );
        let (io, _) = ScriptedIo::new(deliver(
            &unhex(case["raw"].as_str().unwrap()),
            case["delivery"].as_str().unwrap(),
        ));
        let request = HttpRequest {
            method: "GET".into(),
            path: "/".into(),
            headers: vec![("Host".into(), "h".into())],
            body: None,
        };
        let result = fetch_on_stream(Box::new(io), &request, None).await;
        match (result, case.get("error")) {
            (Ok(response), None) => {
                assert_eq!(
                    response.status,
                    case["status"].as_u64().unwrap() as u16,
                    "{name}: status"
                );
                assert_eq!(
                    response.status_text,
                    case["statusText"].as_str().unwrap(),
                    "{name}: status text"
                );
                let expected_headers: Vec<(String, String)> = case["headers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| (p[0].as_str().unwrap().to_owned(), p[1].as_str().unwrap().to_owned()))
                    .collect();
                assert_eq!(
                    fetch_header_entries(&response.headers),
                    expected_headers,
                    "{name}: headers"
                );
                let body = response.body.collect().await;
                match (body, case["body"].get("error")) {
                    (Ok(bytes), None) => assert_eq!(hex(&bytes), case["body"]["hex"].as_str().unwrap(), "{name}: body"),
                    // Decoder messages are zlib's in Node and the decoder
                    // crate's here; the class is what callers see. Framing
                    // failures are this layer's own and match exactly.
                    (Err(error), Some(expected)) => {
                        let framing = expected["name"] == "HttpProtocolError";
                        assert_error_matches(name, &error, expected, framing);
                    }
                    (Ok(_), Some(expected)) => panic!("{name}: expected body error {expected}"),
                    (Err(error), None) => panic!("{name}: unexpected body error {error:?}"),
                }
            }
            (Err(error), Some(expected)) => assert_error_matches(name, &error, expected, true),
            (Ok(response), Some(expected)) => panic!("{name}: expected {expected}, got {}", response.status),
            (Err(error), None) => panic!("{name}: unexpected error {error:?}"),
        }
    }
}
