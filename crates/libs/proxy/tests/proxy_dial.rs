//! The dialers against transcripts recorded from the TS
//! `runProxiedRequest` / `runDirectConnectRequest` over a scripted socket
//! (scripts/golden/proxy-dial.mts): the same connects, TLS upgrades and
//! bytes written, and the same response or error.
//!
//! The scripted server releases each recorded reply once the client has
//! written as many bytes as the TS client had when the server sent it, and
//! closes after the last one. Randomness and the clock are the generator's.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use floway_http::{BoxedIo, HttpError, HttpRequest, RandomSource, RequestBody, TlsOptions};
use floway_proxy::{
    BoxFuture, DialOptions, Entropy, ProxyConfig, ProxyRequestTarget, SocketDial, run_direct_connect_request,
    run_proxied_request,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

const VECTORS: &str = include_str!("proxy-dial.generated.json");

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

struct ServerState {
    /// Replies not yet released: (bytes written before release, reply).
    script: VecDeque<(usize, Vec<u8>)>,
    readable: VecDeque<Vec<u8>>,
    written: Vec<u8>,
    reader: Option<Waker>,
}

impl ServerState {
    fn release(&mut self) {
        while self
            .script
            .front()
            .is_some_and(|(after, _)| self.written.len() >= *after)
        {
            let (_, data) = self.script.pop_front().unwrap();
            self.readable.push_back(data);
        }
        if let Some(waker) = self.reader.take() {
            waker.wake();
        }
    }
}

#[derive(Clone)]
struct ScriptedSocket(Arc<Mutex<ServerState>>);

impl AsyncRead for ScriptedSocket {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let mut state = self.0.lock().unwrap();
        state.release();
        if let Some(mut chunk) = state.readable.pop_front() {
            let n = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..n]);
            if n < chunk.len() {
                state.readable.push_front(chunk.split_off(n));
            }
            return Poll::Ready(Ok(()));
        }
        if state.script.is_empty() {
            // Every reply is out: the server closes.
            return Poll::Ready(Ok(()));
        }
        state.reader = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncWrite for ScriptedSocket {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let mut state = self.0.lock().unwrap();
        state.written.extend_from_slice(buf);
        state.release();
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The generator's fake `socketDial`: one scripted socket, a log of every
/// connect and TLS upgrade, and TLS that writes its prefix and passes bytes
/// through.
struct FakeDial {
    socket: ScriptedSocket,
    connects: Mutex<Vec<Value>>,
    tls: Mutex<Vec<Value>>,
}

impl SocketDial for FakeDial {
    fn connect<'a>(&'a self, host: &'a str, port: u16, tls: bool) -> BoxFuture<'a, io::Result<BoxedIo>> {
        self.connects
            .lock()
            .unwrap()
            .push(json!({ "host": host, "port": port, "tls": tls }));
        let socket = self.socket.clone();
        Box::pin(async move { Ok(Box::new(socket) as BoxedIo) })
    }

    fn start_tls<'a>(&'a self, mut transport: BoxedIo, options: TlsOptions) -> BoxFuture<'a, io::Result<BoxedIo>> {
        self.tls.lock().unwrap().push(json!({
            "host": options.host,
            "verifyHost": options.verify_host,
            "alpn": options.alpn,
            "insecure": options.insecure,
        }));
        Box::pin(async move {
            if let Some(prefix) = options.prefix.filter(|p| !p.is_empty()) {
                transport.write_all(&prefix).await?;
            }
            Ok(transport)
        })
    }
}

/// Byte `i` of the whole random stream is `i & 0xff`; the clock is fixed.
struct CountingEntropy {
    counter: AtomicUsize,
    now: u64,
}

impl RandomSource for CountingEntropy {
    fn fill(&self, buf: &mut [u8]) {
        for byte in buf {
            *byte = (self.counter.fetch_add(1, Ordering::SeqCst) & 0xff) as u8;
        }
    }
}

impl Entropy for CountingEntropy {
    fn unix_seconds(&self) -> u64 {
        self.now
    }
}

fn target_from(value: &Value) -> ProxyRequestTarget {
    ProxyRequestTarget {
        host: value["host"].as_str().unwrap().to_owned(),
        port: value["port"].as_u64().unwrap() as u16,
        tls: value["tls"].as_bool().unwrap(),
        sni: value["sni"].as_str().map(str::to_owned),
        verify_host: value["verifyHost"].as_str().map(str::to_owned),
        alpn: value["alpn"]
            .as_array()
            .map(|alpn| alpn.iter().map(|p| p.as_str().unwrap().to_owned()).collect()),
    }
}

/// `[...new Headers(...)]`: names sorted, repeated lines joined.
fn header_entries(headers: &http::HeaderMap) -> Value {
    let mut names: Vec<&str> = headers.keys().map(http::HeaderName::as_str).collect();
    names.sort_unstable();
    names
        .into_iter()
        .map(|name| {
            let values: Vec<&str> = headers.get_all(name).iter().map(|v| v.to_str().unwrap()).collect();
            json!([name, values.join(", ")])
        })
        .collect()
}

fn describe(error: &HttpError) -> Value {
    let stage = match error {
        HttpError::Dial { stage, .. } => json!(stage.as_str()),
        _ => Value::Null,
    };
    json!({ "name": error.name(), "stage": stage, "message": error.to_string() })
}

#[tokio::test]
async fn dialers_match_the_recorded_transcripts() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let now = vectors["fixedNowSeconds"].as_u64().unwrap();
    let get = &vectors["request"];
    let request = HttpRequest {
        method: get["method"].as_str().unwrap().to_owned(),
        path: get["path"].as_str().unwrap().to_owned(),
        headers: get["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned()))
            .collect(),
        body: None,
    };

    let cases = vectors["transcripts"].as_array().unwrap();
    assert_eq!(cases.len(), 76);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let script = case["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["afterWritten"].as_u64().unwrap() as usize,
                    unhex(e["data"].as_str().unwrap()),
                )
            })
            .collect();
        let state = Arc::new(Mutex::new(ServerState {
            script,
            readable: VecDeque::new(),
            written: Vec::new(),
            reader: None,
        }));
        let fake = Arc::new(FakeDial {
            socket: ScriptedSocket(state.clone()),
            connects: Mutex::default(),
            tls: Mutex::default(),
        });
        let options = DialOptions {
            socket_dial: fake.clone(),
            entropy: Arc::new(CountingEntropy {
                counter: AtomicUsize::new(0),
                now,
            }),
            dial_timeout: None,
        };
        let target = target_from(&case["target"]);

        let run = async {
            let result = match &case["config"] {
                Value::Null => run_direct_connect_request(&target, &request, &options).await,
                config => {
                    let config: ProxyConfig = serde_json::from_value(config.clone()).unwrap();
                    run_proxied_request(&config, &target, &request, &options).await
                }
            };
            match result {
                Ok(response) => {
                    let status = response.status;
                    let headers = header_entries(&response.headers);
                    let body = match response.body.collect().await {
                        Ok(bytes) => json!({ "text": String::from_utf8(bytes.to_vec()).unwrap() }),
                        Err(error) => json!({ "error": describe(&error) }),
                    };
                    json!({ "status": status, "headers": headers, "body": body })
                }
                Err(error) => json!({ "error": describe(&error) }),
            }
        };
        // A dialer that waits for bytes the server never sends hangs here
        // instead of failing; the deadline turns that into a failure.
        let outcome = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{name}: no outcome; written so far {}",
                    hex(&state.lock().unwrap().written)
                )
            });

        assert_eq!(
            Value::Array(fake.connects.lock().unwrap().clone()),
            case["connects"],
            "{name}: connects"
        );
        assert_eq!(
            Value::Array(fake.tls.lock().unwrap().clone()),
            case["tls"],
            "{name}: tls"
        );
        assert_eq!(
            hex(&state.lock().unwrap().written),
            case["written"].as_str().unwrap(),
            "{name}: written"
        );
        for key in ["status", "headers", "body", "error"] {
            assert_eq!(outcome.get(key), case.get(key), "{name}: {key}");
        }
    }
}

#[tokio::test]
async fn claude_https_uses_buns_http_head_on_a_direct_connect_stream() {
    let state = Arc::new(Mutex::new(ServerState {
        script: VecDeque::from([(0, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec())]),
        readable: VecDeque::new(),
        written: Vec::new(),
        reader: None,
    }));
    let fake = Arc::new(FakeDial {
        socket: ScriptedSocket(state.clone()),
        connects: Mutex::default(),
        tls: Mutex::default(),
    });
    let options = DialOptions {
        socket_dial: fake,
        entropy: Arc::new(CountingEntropy {
            counter: AtomicUsize::new(0),
            now: 0,
        }),
        dial_timeout: None,
    };
    let target = ProxyRequestTarget {
        host: "api.anthropic.com".to_owned(),
        port: 443,
        tls: true,
        ..ProxyRequestTarget::default()
    };
    let request = HttpRequest {
        method: "POST".to_owned(),
        path: "/v1/messages?beta=true".to_owned(),
        headers: vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), "Bearer token".to_owned()),
            ("X-Test".to_owned(), "one".to_owned()),
            ("X-Test".to_owned(), "two".to_owned()),
        ],
        body: Some(RequestBody::Bytes(Bytes::from_static(b"abc"))),
    };
    run_direct_connect_request(&target, &request, &options).await.unwrap();
    let written = state.lock().unwrap().written.clone();
    assert_eq!(
        String::from_utf8(written).unwrap(),
        "POST /v1/messages?beta=true HTTP/1.1\r\n\
         Accept: application/json\r\n\
         Authorization: Bearer token\r\n\
         X-Test: one\r\n\
         X-Test: two\r\n\
         Connection: keep-alive\r\n\
         Host: api.anthropic.com\r\n\
         Accept-Encoding: gzip, deflate, br, zstd\r\n\
         Content-Length: 3\r\n\r\n\
         abc"
    );
}
