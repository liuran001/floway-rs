//! Conversations over a Responses session against the TypeScript runtime:
//! `scripts/golden/responses-session.mts`. The upstream answers as it did
//! there, over a WebSocket in memory.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use floway_http::{
    BoxFuture, Fetcher, HttpError, HttpHeaders, RandomSource, WebSocketConnection, WebSocketDialer, WsUpgradeOptions,
    ws_connect_on_stream,
};
use floway_json::{Json, ObjectExt as _, encode_base64, parse};
use floway_platform::FileStore;
use floway_protocols::common::{BufferedHttpBody, ProtocolStreamError};
use floway_protocols::openai_responses::content_hash::OpenAIResponsesHasher;
use floway_upstream_runtime::error::{OperationError, StreamFailure};
use floway_upstream_runtime::graceful_interrupt::{GracefulInterrupt, InterruptAnswer};
use floway_upstream_runtime::http::{CapturedRequest, HttpCapture, HttpCaptureRecorder};
use floway_upstream_runtime::ops::{EventStream, OpenAIResponses, OperationOk, ProtocolOp as _};
use floway_upstream_runtime::responses_session::{
    ContinuationRefusal, ResponsesSessionStore, SessionCall, SessionMatch, SessionRecord, continuation_refusal,
    manage_responses_session,
};
use floway_upstream_runtime::responses_turn::{ResponsesTurn, send_responses_turn};
use floway_upstream_runtime::send::Exchange;
use floway_upstream_runtime::services::{MutateState, UpstreamHttp, UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_runtime::web_socket::{WebSocketOwner, WebSocketSlot};
use floway_upstream_runtime::{ResponseHead, UpstreamContractError};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::StreamExt;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::task::JoinHandle;

fn vectors() -> Json {
    match std::env::var("FLOWAY_SESSION_VECTORS") {
        Ok(path) => parse(&std::fs::read_to_string(path).unwrap()).unwrap(),
        Err(_) => parse(include_str!("responses-session.generated.json")).unwrap(),
    }
}

fn str_of<'v>(value: &'v Json, key: &str) -> &'v str {
    value
        .get(key)
        .and_then(Json::as_str)
        .unwrap_or_else(|| panic!("{key} in {value:?}"))
}

fn list<'v>(value: &'v Json, key: &str) -> &'v [Json] {
    value.get(key).and_then(Json::as_array).unwrap()
}

fn number(value: &Json, key: &str) -> usize {
    value.get(key).and_then(Json::as_index).unwrap() as usize
}

fn flag(value: &Json, key: &str) -> bool {
    value.get(key).and_then(Json::as_bool).unwrap_or(false)
}

fn strings<'s>(values: impl IntoIterator<Item = &'s str>) -> Json {
    Json::array(values.into_iter().map(Json::from).collect())
}

fn header_lines(headers: &HttpHeaders) -> Json {
    let lines = headers.to_wire();
    let lines = lines
        .iter()
        .map(|(name, value)| strings([&*name.to_lowercase(), value]));
    Json::array(lines.collect())
}

/// What an upstream will do in a turn, and what it saw.
#[derive(Default)]
struct Script {
    dials: VecDeque<Json>,
    reactions: VecDeque<Json>,
    http: VecDeque<Json>,
    calls: Vec<Json>,
    lookups: Vec<Json>,
    log: Vec<Json>,
}

#[derive(Default)]
struct Upstream {
    script: Mutex<Script>,
    connections: Mutex<Vec<JoinHandle<()>>>,
}

struct Zeros;

impl RandomSource for Zeros {
    fn fill(&self, buf: &mut [u8]) {
        buf.fill(0);
    }
}

async fn read_frame(io: &mut DuplexStream) -> Option<(u8, Vec<u8>)> {
    let first = io.read_u8().await.ok()?;
    let length = match io.read_u8().await.ok()? & 0x7f {
        126 => u64::from(io.read_u16().await.ok()?),
        127 => io.read_u64().await.ok()?,
        short => u64::from(short),
    };
    // Of zeros, as the client's random numbers are.
    assert_eq!(io.read_u32().await.ok()?, 0);
    let mut payload = vec![0; length as usize];
    io.read_exact(&mut payload).await.ok()?;
    Some((first & 0x0f, payload))
}

async fn write_frame(io: &mut DuplexStream, opcode: u8, payload: &[u8]) {
    let mut frame = vec![0x80 | opcode];
    match u8::try_from(payload.len()) {
        Ok(short @ ..126) => frame.push(short),
        _ => {
            frame.push(127);
            frame.extend((payload.len() as u64).to_be_bytes());
        }
    }
    frame.extend(payload);
    io.write_all(&frame).await.unwrap();
}

impl Upstream {
    /// Answers messages until the connection ends.
    async fn serve(self: Arc<Self>, mut io: DuplexStream, headers: String) {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(io.read_u8().await.unwrap());
        }
        let request = String::from_utf8(request).unwrap();
        let mut lines = request.lines().filter_map(|line| line.split_once(": "));
        let key = lines.find(|(name, _)| *name == "Sec-WebSocket-Key").unwrap().1;
        let accept = encode_base64(&Sha1::digest(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11")));
        let head = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{headers}\r\n"
        );
        io.write_all(head.as_bytes()).await.unwrap();
        while let Some((opcode, payload)) = read_frame(&mut io).await {
            if opcode != 1 {
                return;
            }
            let reaction = {
                let mut script = self.script.lock().unwrap();
                script
                    .calls
                    .push(strings(["ws", std::str::from_utf8(&payload).unwrap()]));
                script.reactions.pop_front().expect("a reaction to the message")
            };
            for frame in list(&reaction, "frames") {
                match frame.as_str().unwrap() {
                    "@binary" => write_frame(&mut io, 2, &[1]).await,
                    text => write_frame(&mut io, 1, text.as_bytes()).await,
                }
            }
            match reaction.get("end") {
                None => {}
                Some(Json::Text(_)) => return,
                Some(end) => {
                    let code = number(end, "code") as u16;
                    let payload = [&code.to_be_bytes(), str_of(end, "reason").as_bytes()].concat();
                    write_frame(&mut io, 8, &payload).await;
                    // The client says goodbye too.
                    read_frame(&mut io).await;
                    return;
                }
            }
        }
    }

    async fn dial(self: Arc<Self>) -> Result<WebSocketConnection, HttpError> {
        let dial = self
            .script
            .lock()
            .unwrap()
            .dials
            .pop_front()
            .expect("an answer to the dial");
        if dial.get("rejected").is_some() {
            return Err(HttpError::UpgradeRejected {
                status: number(&dial, "rejected") as u16,
                status_text: "No".into(),
                headers: vec![("content-type".into(), str_of(&dial, "type").into())],
                body: Bytes::copy_from_slice(str_of(&dial, "body").as_bytes()),
            });
        }
        if dial.get("transport").is_some() {
            return Err(HttpError::transport(str_of(&dial, "transport")));
        }
        if dial.get("local").is_some() {
            return Err(HttpError::Local(str_of(&dial, "local").into()));
        }
        let lines = list(&dial, "headers").iter().map(|line| {
            let line = line.as_array().unwrap();
            format!("{}: {}\r\n", line[0].as_str().unwrap(), line[1].as_str().unwrap())
        });
        let (client, server) = duplex(1024 * 1024);
        let serving = tokio::spawn(self.clone().serve(server, lines.collect()));
        self.connections.lock().unwrap().push(serving);
        let options = WsUpgradeOptions {
            host: "up.test".to_owned(),
            path: "/v1/responses".to_owned(),
            ..WsUpgradeOptions::default()
        };
        ws_connect_on_stream(Box::new(client), &options, None, Arc::new(Zeros)).await
    }

    async fn answer_http(self: Arc<Self>, payload: Json) -> Exchange<OperationOk<EventStream>> {
        let reaction = {
            let mut script = self.script.lock().unwrap();
            script.calls.push(strings(["http", &payload.stringify().unwrap()]));
            script.http.pop_front().expect("an answer to the request")
        };
        let head = || ResponseHead {
            status: number(&reaction, "status") as u16,
            headers: HttpHeaders::new(),
        };
        let outcome = if reaction.get("transport").is_some() {
            Err(OperationError::transport(HttpError::transport(str_of(
                &reaction,
                "transport",
            ))))
        } else if let Some(body) = reaction.get("raw") {
            Err(OperationError::Raw {
                head: head(),
                body: BufferedHttpBody::Json(body.clone()),
            })
        } else if let Some(error) = reaction.get("protocol") {
            Err(OperationError::Protocol {
                head: head(),
                error: error.clone(),
            })
        } else {
            let mut events: Vec<_> = list(&reaction, "events").iter().cloned().map(Ok).collect();
            if reaction.get("fails").is_some() {
                let failure = ProtocolStreamError::Parse {
                    message: str_of(&reaction, "fails").into(),
                    raw: String::new(),
                    source: None,
                };
                events.push(Err(failure.into()));
            }
            Ok(OperationOk {
                head: ResponseHead {
                    status: 200,
                    headers: HttpHeaders::new(),
                },
                body: Box::pin(futures_util::stream::iter(events)) as EventStream,
            })
        };
        Exchange {
            outcome,
            dial_started_at: None,
        }
    }
}

struct Dialer(Arc<Upstream>);

impl WebSocketDialer for Dialer {
    fn connect(
        &self,
        url: String,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<WebSocketConnection, HttpError>> {
        assert_eq!(url, "wss://up.test/v1/responses");
        assert_eq!(headers, [("authorization".to_owned(), "Bearer k".to_owned())]);
        Box::pin(self.0.clone().dial())
    }
}

impl UpstreamHttp for Dialer {
    fn fetcher(&self, _: &UpstreamSnapshot) -> Arc<dyn Fetcher> {
        unreachable!()
    }

    fn web_socket_dialer(&self, _: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer> {
        Arc::new(Dialer(self.0.clone()))
    }
}

struct Capture(Arc<Upstream>);

struct Recorder {
    upstream: Arc<Upstream>,
    is_ended: bool,
}

impl Recorder {
    fn log(&self, line: String) {
        self.upstream.script.lock().unwrap().log.push(Json::text(line));
    }
}

impl HttpCapture for Capture {
    fn begin(&self, request: CapturedRequest<'_>) -> Box<dyn HttpCaptureRecorder> {
        let recorder = Recorder {
            upstream: self.0.clone(),
            is_ended: false,
        };
        recorder.log(format!("begin {} {}", request.method, request.url));
        Box::new(recorder)
    }
}

impl HttpCaptureRecorder for Recorder {
    fn response(&mut self, head: &ResponseHead) {
        let headers = header_lines(&head.headers).stringify().unwrap();
        self.log(format!("head {} {headers}", head.status));
    }
    fn chunk(&mut self, chunk: &Bytes) {
        self.log(format!("chunk {}", str::from_utf8(chunk).unwrap()));
    }
    fn finish(mut self: Box<Self>) {
        self.is_ended = true;
        self.log("finish".into());
    }
    fn fail(mut self: Box<Self>, error: &(dyn std::error::Error + 'static)) {
        self.is_ended = true;
        self.log(format!("fail {error}"));
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if !self.is_ended {
            self.log("cancel".into());
        }
    }
}

struct NoImages;

impl floway_images::ImageProcessor for NoImages {
    fn compress_to_webp(
        &self,
        _: bytes::Bytes,
        _: Option<floway_images::ImageDimensions>,
    ) -> floway_http::BoxFuture<'_, anyhow::Result<bytes::Bytes>> {
        unreachable!("no operation here changes images")
    }
}

struct NoRepo;

impl UpstreamRuntimeRepo for NoRepo {
    fn now_ms(&self) -> i64 {
        unreachable!()
    }
    fn get_by_id(&self, _: &str) -> BoxFuture<'static, anyhow::Result<Option<(UpstreamRecord, i64)>>> {
        unreachable!()
    }
    fn disable(&self, _: &str, _: i64) -> BoxFuture<'static, anyhow::Result<bool>> {
        unreachable!()
    }

    fn save_state(&self, _: &str, _: MutateState) -> BoxFuture<'static, anyhow::Result<()>> {
        unreachable!()
    }
    fn record_metric(
        &self,
        _: &str,
        _: UpstreamMetricIdentity,
        _: f64,
        _: i64,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        unreachable!()
    }
}

type Rows = Arc<Mutex<BTreeMap<(String, String), SessionRecord>>>;

struct Store {
    hasher: OpenAIResponsesHasher,
    rows: Rows,
    upstream: Arc<Upstream>,
}

impl ResponsesSessionStore for Store {
    fn hasher(&self) -> &OpenAIResponsesHasher {
        &self.hasher
    }

    fn lookup_longest_prefix(
        &self,
        upstream_id: &str,
        candidates: Vec<String>,
        now_ms: i64,
    ) -> BoxFuture<'static, anyhow::Result<Option<SessionMatch>>> {
        let hashes = strings(candidates.iter().map(String::as_str));
        self.upstream.script.lock().unwrap().lookups.push(hashes);
        let rows = self.rows.lock().unwrap();
        let mut found = candidates
            .into_iter()
            .filter_map(|hash| rows.get(&(upstream_id.to_owned(), hash)));
        let found = found.find(|row| row.expires_at > now_ms).map(|row| SessionMatch {
            prefix_hash: row.prefix_hash.clone(),
            response_id: row.response_id.clone(),
            expires_at: row.expires_at,
        });
        Box::pin(async { Ok(found) })
    }

    fn upsert(&self, record: SessionRecord) -> BoxFuture<'static, anyhow::Result<()>> {
        let key = (record.upstream_id.clone(), record.prefix_hash.clone());
        self.rows.lock().unwrap().insert(key, record);
        Box::pin(async { Ok(()) })
    }

    fn delete_ancestors(&self, upstream_id: &str, prefix_hash: &str) -> BoxFuture<'static, anyhow::Result<()>> {
        let mut rows = self.rows.lock().unwrap();
        let mut next = Some(prefix_hash.to_owned());
        while let Some(row) = next.and_then(|hash| rows.remove(&(upstream_id.to_owned(), hash))) {
            next = row.parent_prefix_hash;
        }
        Box::pin(async { Ok(()) })
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

fn json_text(value: &Json) -> Json {
    Json::text(value.stringify().unwrap())
}

fn error_shown(error: &OperationError) -> Json {
    let (kind, value, head) = match error {
        OperationError::Protocol { head, error } => ("protocol", json_text(error), Some(head)),
        OperationError::Raw { head, body } => {
            let body = match body {
                BufferedHttpBody::Json(value) => ("json", json_text(value)),
                BufferedHttpBody::Text(text) => ("text", Json::from(text.as_str())),
                BufferedHttpBody::None => ("none", Json::Null),
                BufferedHttpBody::Bytes(_) => panic!("{body:?}"),
            };
            ("raw", Json::object([body]), Some(head))
        }
        OperationError::Transport { head, error } => {
            let mut shown = vec![("message", Json::text(error.to_string()))];
            if let Some(contract) = error.downcast_ref::<UpstreamContractError>() {
                shown.push(("snippet", Json::text(contract.body_snippet.clone())));
            }
            ("transport", Json::object(shown), head.as_ref())
        }
        OperationError::Internal(error) => {
            return Json::object([("internal", Json::text(error.to_string()))]);
        }
    };
    let mut shown = vec![(kind, value)];
    if let Some(head) = head {
        shown.push(("status", Json::from(u64::from(head.status))));
        shown.push(("headers", header_lines(&head.headers)));
    }
    Json::object(shown)
}

/// Lets the connections' own tasks do what they can: the clock only moves once
/// nothing else does.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

struct Replay {
    upstream: Arc<Upstream>,
    slot: Arc<WebSocketSlot>,
    rows: Rows,
    subkey: [u8; 32],
    files: Arc<FileStore>,
}

fn limit(headers: &[(String, String)]) -> Option<u64> {
    let mut headers = headers.iter();
    let limit = headers.find(|(name, _)| name.eq_ignore_ascii_case("x-codex-websocket-max-message-bytes"))?;
    limit.1.parse().ok()
}

fn snapshot(id: &str, version: i64) -> UpstreamSnapshot {
    let record: UpstreamRecord = serde_json::from_value(serde_json::json!({
        "id": id, "kind": "custom", "name": "U", "enabled": true, "usageRefreshIntervalMinutes": 0, "sortOrder": 0,
        "createdAt": "", "updatedAt": "", "config": {}, "state": null, "optionOverrides": {},
        "disabledPublicModelIds": [], "proxyFallbackList": [], "modelPrefix": null, "hue": 0
    }))
    .unwrap();
    UpstreamSnapshot::new(&record, version)
}

impl Replay {
    async fn turn(&self, turn: &Json) -> Json {
        *self.upstream.script.lock().unwrap() = Script {
            dials: list(turn, "dials").iter().cloned().collect(),
            reactions: list(turn, "reactions").iter().cloned().collect(),
            http: list(turn, "http").iter().cloned().collect(),
            ..Script::default()
        };
        if flag(turn, "drops")
            && let Some(connection) = self.upstream.connections.lock().unwrap().last()
        {
            connection.abort();
        }
        if flag(turn, "expires") {
            for row in self.rows.lock().unwrap().values_mut() {
                row.expires_at = 0;
            }
        }
        settle().await;
        let upstream = snapshot(str_of(turn, "upstream"), number(turn, "version") as i64);
        self.slot.evict_mismatched(&WebSocketOwner {
            upstream_id: upstream.id.clone(),
            upstream_version: upstream.version,
            operation: OpenAIResponses::NAME,
        });

        let interrupt = Arc::new(GracefulInterrupt::default());
        let has_socket = flag(turn, "withSocket");
        let store = Store {
            hasher: OpenAIResponsesHasher::new(self.subkey).unwrap(),
            rows: self.rows.clone(),
            upstream: self.upstream.clone(),
        };
        let services = UpstreamServices {
            http: Arc::new(Dialer(self.upstream.clone())),
            capture: Some(Arc::new(Capture(self.upstream.clone()))),
            repo: Arc::new(NoRepo),
            files: self.files.clone(),
            images: Arc::new(NoImages),
            web_sockets: has_socket.then(|| self.slot.clone()),
            graceful_interrupt: has_socket.then(|| interrupt.clone()),
            responses_session: flag(turn, "withStore").then(|| Arc::new(store) as Arc<dyn ResponsesSessionStore>),
            background: Default::default(),
        };
        let model_id = str_of(turn, "model");
        let model: UpstreamModel =
            serde_json::from_value(serde_json::json!({ "id": "m", "upstreamModelId": model_id, "kind": "generation" }))
                .unwrap();
        let payload = parse(str_of(turn, "payload")).unwrap();
        let scope = str_of(turn, "scope");

        let (services, upstream) = (&services, &upstream);
        let exchange = async {
            manage_responses_session(SessionCall {
                services,
                upstream,
                model: &model,
                payload: &payload,
                retention_seconds: number(turn, "retention") as i64,
                scope_key: scope.to_owned(),
                allows_web_socket: flag(turn, "webSocket"),
                send_http: &|payload| Box::pin(self.upstream.clone().answer_http(payload)),
                send_web_socket: &|payload, connection_key| {
                    let mut message =
                        Json::object([("type", Json::from("response.create")), ("model", Json::from(model_id))]);
                    let entries = message.as_object_mut().unwrap();
                    entries.spread(payload.as_object().unwrap());
                    Box::pin(async move {
                        let options = ResponsesTurn {
                            connection_key: &connection_key,
                            url: "wss://up.test/v1/responses".to_owned(),
                            headers: [("authorization", "Bearer k")].into_iter().collect(),
                            message,
                            max_message_bytes: Some(limit),
                            control_events: Some(Box::new(|event| {
                                event.get("type").and_then(Json::as_str) == Some("codex.rate_limits")
                            })),
                            can_interrupt: true,
                        };
                        send_responses_turn(services, &self.slot, upstream, options).await
                    })
                },
            })
            .await
        };

        let mut answer = None;
        let result = match exchange.await.outcome {
            Err(error) => error_shown(&error),
            Ok(response) => {
                let headers = header_lines(&response.head.headers);
                let (events, failed) = consume(turn, response.body, &interrupt, &mut answer).await;
                Json::object([("events", events), ("failed", failed), ("headers", headers)])
            }
        };
        settle().await;
        let key = format!("[\"{}\",{},\"{scope}\"]", upstream.id, upstream.version);
        let mut shown = vec![("result", result)];
        if let Some(answer) = answer {
            shown.push(("answer", answer.read()));
        }
        shown.push(("after", self.after(&key)));
        let script = std::mem::take(&mut *self.upstream.script.lock().unwrap());
        let unused = script.dials.len() + script.reactions.len() + script.http.len();
        shown.insert(0, ("calls", Json::array(script.calls)));
        shown.push(("lookups", Json::array(script.lookups)));
        shown.push(("log", Json::array(script.log)));
        assert_eq!(unused, 0, "{shown:?}");
        Json::object(shown)
    }

    fn after(&self, key: &str) -> Json {
        let state = self.slot.state(key).map_or(Json::Null, |state| {
            Json::array(vec![
                Json::from(state.upstream_model_id),
                Json::from(state.request_props_hash),
                Json::from(state.prefix_hash),
                Json::from(state.prefix_length as u64),
                Json::from(state.response_id),
                Json::Bool(state.is_durable),
            ])
        });
        let connections = self.upstream.connections.lock().unwrap();
        let open = connections
            .iter()
            .map(|connection| Json::Bool(!connection.is_finished()));
        let rows = self.rows.lock().unwrap();
        let mut rows: Vec<_> = rows.values().collect();
        rows.sort_by(|a, b| a.prefix_hash.cmp(&b.prefix_hash));
        let rows = rows.into_iter().map(|row| {
            let lifetime = match row.expires_at {
                0 => 0,
                // As far as this test may take.
                at => ((at - now_ms()) as f64 / 60_000.0).ceil() as u64 * 60_000,
            };
            Json::array(vec![
                Json::from(row.upstream_id.as_str()),
                Json::from(row.prefix_hash.as_str()),
                Json::from(row.response_id.as_str()),
                row.parent_prefix_hash.as_deref().map_or(Json::Null, Json::from),
                Json::from(lifetime),
            ])
        });
        Json::object([
            ("state", state),
            ("generation", self.slot.generation(key).map_or(Json::Null, Json::from)),
            ("isCoolingDown", Json::Bool(self.slot.is_cooling_down(key))),
            ("open", Json::array(open.collect())),
            ("rows", Json::array(rows.collect())),
        ])
    }
}

enum Answer {
    Unclaimed,
    Claimed(tokio::sync::oneshot::Receiver<InterruptAnswer>),
}

impl Answer {
    fn read(self) -> Json {
        match self {
            Self::Unclaimed => Json::from("unclaimed"),
            Self::Claimed(mut answer) => match answer.try_recv() {
                Ok(InterruptAnswer::Accepted) => Json::from("accepted"),
                Ok(InterruptAnswer::Rejected) => Json::from("rejected"),
                Err(TryRecvError::Closed) => Json::Null,
                Err(TryRecvError::Empty) => panic!("the turn is over"),
            },
        }
    }
}

/// The events a client gets, who may interrupt the turn or leave.
async fn consume(
    turn: &Json,
    mut stream: EventStream,
    interrupt: &GracefulInterrupt,
    answer: &mut Option<Answer>,
) -> (Json, Json) {
    let (mut events, mut failed) = (Vec::new(), Json::Null);
    let left_at = turn.get("leftAt").and_then(Json::as_index).map(|at| at as usize);
    while left_at != Some(events.len()) {
        // The connection is as far ahead as TypeScript's, which has no wire.
        settle().await;
        match stream.next().await {
            None => break,
            Some(Ok(event)) => events.push(json_text(&event)),
            Some(Err(failure)) => {
                failed = Json::text(match &failure {
                    StreamFailure::Transport(error) => error.to_string(),
                    failure => failure.to_string(),
                });
                continue;
            }
        }
        if events.len() == number(turn, "interruptAt") {
            settle().await;
            let claimed = interrupt.trigger();
            *answer = Some(claimed.map_or(Answer::Unclaimed, Answer::Claimed));
        }
    }
    (Json::array(events), failed)
}

#[tokio::test(start_paused = true)]
async fn conversations_go_on_alike() {
    let vectors = vectors();
    let mut subkey = [0; 32];
    for (at, byte) in subkey.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&str_of(&vectors, "subkey")[at * 2..][..2], 16).unwrap();
    }
    let directory = tempfile::tempdir().unwrap();
    let files = Arc::new(FileStore::open(directory.path()).unwrap());
    for (session, turns) in list(&vectors, "sessions").iter().enumerate() {
        let replay = Replay {
            upstream: Arc::default(),
            slot: Arc::default(),
            rows: Arc::default(),
            subkey,
            files: files.clone(),
        };
        for (at, turn) in turns.as_array().unwrap().iter().enumerate() {
            let shown = replay.turn(turn).await;
            for (key, value) in shown.as_object().unwrap() {
                assert_eq!(
                    value.stringify().unwrap(),
                    turn.get(key)
                        .map(|value| value.stringify().unwrap())
                        .unwrap_or_default(),
                    "{key} of turn {at} in session {session}",
                );
            }
        }
    }
}

#[test]
fn refused_continuations_are_told_alike() {
    for case in list(&vectors(), "refusals") {
        let error = OperationError::Protocol {
            head: ResponseHead {
                status: number(case, "status") as u16,
                headers: HttpHeaders::new(),
            },
            error: parse(str_of(case, "error")).unwrap(),
        };
        let refusal = match continuation_refusal(&error) {
            None => "none",
            Some(ContinuationRefusal::NotFound) => "not_found",
            Some(ContinuationRefusal::Unsupported) => "unsupported",
        };
        assert_eq!(refusal, str_of(case, "refusal"), "{}", str_of(case, "error"));
    }
}
