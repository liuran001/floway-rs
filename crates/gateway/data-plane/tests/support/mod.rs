//! A server with a scripted upstream, after `mock-upstream.ts` and
//! `scripts/golden/data-plane/harness.mts`.

#![allow(dead_code, reason = "no test uses all of it")]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use bytes::Bytes;
use floway_gateway_data_plane::{CodexCatalogs, Environment, data_plane_routes};
use floway_gateway_dial::{DialEnvironment, ProxyEntry, Transport};
use floway_gateway_dump::{DumpBroker, DumpStore, Dumps};
use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_gateway_runtime::Auth;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpRequest, HttpResponse, RequestBody, ResponseBody,
    WebSocketConnection, WsUpgradeOptions, read_replayable_body, ws_connect_on_stream,
};
use floway_images::{ImageDimensions, ImageProcessor};
use floway_json::{Json, JsonObject, ObjectExt};
use floway_platform::FileStore;
use floway_protocols::common::HttpRequestBody;
use floway_protocols::openai_responses::to_compact_payload;
use floway_proxy::{ProxyRequestTarget, SystemEntropy, WebSocketRequest};
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::graceful_interrupt::{InterruptAnswer, InterruptRequest};
use floway_upstream_runtime::ops::{
    self, EventStream, Handler, OperationOk, ProtocolOp, ResponsesAction, ResponsesRequest, UpstreamCall,
    UpstreamPipelines, decode_response,
};
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, UpstreamRegistry};
use floway_upstream_runtime::responses_session::{SessionCall, manage_responses_session};
use floway_upstream_runtime::send::{Exchange, exchange};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{ResponsesStore, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use floway_upstream_shared::url::join_base_and_path;
use futures_util::StreamExt;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use serde::Deserialize;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;

mod socket;

use socket::UpstreamSocket;

/// A clock that tests set, and ids that are never the same.
#[derive(Default)]
pub struct Env {
    pub now: AtomicI64,
    drawn: AtomicU32,
}

impl RepoEnv for Env {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::Relaxed)
    }

    fn fill_random(&self, buf: &mut [u8]) {
        let drawn = self.drawn.fetch_add(1, Ordering::Relaxed) + 1;
        for (index, byte) in buf.iter_mut().enumerate() {
            *byte = (drawn * 31 + index as u32 * 17 + (drawn >> 8)) as u8;
        }
    }
}

/// A request that an upstream was sent. Its headers are in order.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Sent {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// The connection fails with `fails` after `chunks`, or instead of them.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Answer {
    pub status: Option<u16>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub chunks: Option<Vec<String>>,
    pub fails: Option<String>,
    /// What answers a message on a WebSocket.
    pub frames: Option<Vec<String>>,
    /// The connection is closed after that.
    pub closes: Option<Closes>,
    /// Seconds to wait for the head, and for each chunk.
    #[serde(skip)]
    pub waits: (u64, u64),
}

#[derive(Debug, Clone, Deserialize)]
pub struct Closes {
    pub code: u16,
    pub reason: String,
}

pub fn unbase64(text: &str) -> Vec<u8> {
    floway_json::decode_canonical_base64(text).unwrap()
}

/// Answers in the order of its script.
#[derive(Default)]
pub struct Script {
    pub answers: Mutex<VecDeque<(Sent, Answer)>>,
    pub sent: Mutex<Vec<Sent>>,
    /// What the web answers. Requests to it may come in any order.
    pub outside: Mutex<Vec<(Sent, Answer)>>,
    pub sent_outside: Mutex<Vec<Sent>>,
    /// How many WebSockets of upstreams are open.
    pub sockets: AtomicUsize,
}

/// As iterating over `Headers` lists them.
fn header_lines(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut lines = BTreeMap::<String, String>::new();
    for (name, value) in headers {
        let line = lines.entry(name.to_ascii_lowercase());
        let line = line.and_modify(|known| *known += &format!(", {value}"));
        line.or_insert_with(|| value.clone());
    }
    lines.into_iter().collect()
}

impl Script {
    /// The next answer to such a request, which is noted.
    fn answer(&self, sent: Sent) -> Answer {
        let answer = {
            // Hosted tools call upstreams side by side, in an order of their own.
            let mut answers = self.answers.lock().unwrap();
            let is_alike = |known: &Sent| known.url == sent.url && known.method == sent.method;
            let same = answers
                .iter()
                .position(|(known, _)| is_alike(known) && known.body == sent.body);
            // Bodies may hold identifiers made here.
            let at = same.or_else(|| answers.iter().position(|(known, _)| is_alike(known)));
            answers.remove(at.unwrap_or_default())
        };
        self.sent.lock().unwrap().push(sent);
        answer.expect("an answer to every request").1
    }
}

/// What vendors ask of accounts besides requests of clients.
const ASIDE: [&str; 5] = ["/api/usage", "/api/balance", "/api/me", "/v1/usages", "/v1/me"];

/// Whether the request goes to the web, not to an upstream, or is beside
/// those of clients.
pub fn is_outside(url: &str) -> bool {
    let hosts = [
        "https://api.tavily.com/",
        "https://img.example/",
        "http://img.example/",
        "https://raw.githubusercontent.com/",
    ];
    hosts.iter().any(|host| url.starts_with(host)) || ASIDE.iter().any(|path| url.ends_with(path))
}

async fn wait(seconds: u64) {
    if seconds > 0 {
        tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
    }
}

fn failure(message: String) -> HttpError {
    HttpError::transport(message)
}

impl Answer {
    async fn respond(self) -> Result<HttpResponse, HttpError> {
        let (before, between) = self.waits;
        wait(before).await;
        let mut chunks: Vec<Result<Bytes, HttpError>> = match self.chunks {
            Some(chunks) => chunks.iter().map(|chunk| Ok(unbase64(chunk).into())).collect(),
            None => return Err(failure(self.fails.expect("an answer without chunks fails"))),
        };
        chunks.extend(self.fails.map(|message| Err(failure(message))));
        let mut headers = http::HeaderMap::new();
        for (name, value) in self.headers {
            headers.append(
                http::HeaderName::try_from(name).unwrap(),
                http::HeaderValue::try_from(value.trim()).unwrap(),
            );
        }
        Ok(HttpResponse {
            status: self.status.unwrap_or(200),
            status_text: String::new(),
            headers,
            body: ResponseBody::from_stream(Box::pin(futures_util::stream::iter(chunks).then(
                move |chunk| async move {
                    wait(between).await;
                    chunk
                },
            ))),
        })
    }
}

fn missing() -> Answer {
    Answer {
        status: Some(404),
        chunks: Some(Vec::new()),
        ..Answer::default()
    }
}

/// `imageProcessor` of `harness.mts`.
struct MockImages;

impl ImageProcessor for MockImages {
    fn compress_to_webp(&self, input: Bytes, target: Option<ImageDimensions>) -> BoxFuture<'_, anyhow::Result<Bytes>> {
        Box::pin(async move {
            anyhow::ensure!(
                !input.windows(6).any(|part| part == b"broken"),
                "Input buffer contains unsupported image format"
            );
            let target = target.map_or("orig".into(), |size| format!("{}x{}", size.width, size.height));
            Ok(format!("webp {target} {}", floway_platform::sha256_hex(&input)).into())
        })
    }
}

struct Upstreams(Arc<Script>);

impl Transport for Upstreams {
    fn direct_fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let body = match request.body {
                None => Bytes::new(),
                Some(RequestBody::Bytes(bytes)) => bytes,
                Some(RequestBody::Replayable(body)) => read_replayable_body(&*body).await?,
            };
            let sent = Sent {
                url: request.url,
                method: request.method,
                headers: header_lines(&request.headers),
                // As TS decodes what it records.
                body: String::from_utf8_lossy(&body).into_owned(),
            };
            if is_outside(&sent.url) {
                let answer = {
                    let mut outside = self.0.outside.lock().unwrap();
                    let found = outside.iter().position(|(known, _)| *known == sent);
                    found.map(|at| outside.remove(at).1)
                };
                self.0.sent_outside.lock().unwrap().push(sent);
                return answer.unwrap_or_else(missing).respond().await;
            }
            self.0.answer(sent).respond().await
        })
    }

    fn direct_connect<'a>(
        &'a self,
        _: &'a ProxyRequestTarget,
        _: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        unreachable!()
    }

    fn proxied<'a>(
        &'a self,
        _: &'a ProxyEntry,
        _: &'a ProxyRequestTarget,
        _: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        unreachable!()
    }

    fn web_socket<'a>(
        &'a self,
        _: Option<&'a ProxyEntry>,
        target: &'a ProxyRequestTarget,
        request: &'a WebSocketRequest,
    ) -> BoxFuture<'a, Result<WebSocketConnection, HttpError>> {
        Box::pin(async move {
            assert!(target.tls && target.port == 443);
            let url = format!("https://{}{}", target.host, request.path);
            let answer = self.0.answer(Sent {
                url: url.clone(),
                method: "UPGRADE".into(),
                headers: header_lines(&request.headers),
                body: String::new(),
            });
            if let Some(message) = answer.fails {
                return Err(failure(message));
            }
            let options = WsUpgradeOptions {
                host: target.host.clone(),
                path: request.path.clone(),
                headers: request.headers.clone(),
                subprotocols: Vec::new(),
            };
            let socket = UpstreamSocket::new(self.0.clone(), url, answer);
            ws_connect_on_stream(Box::new(socket), &options, None, Arc::new(SystemEntropy)).await
        })
    }
}

/// `createMockHttpPipelines`.
struct MockUpstream {
    kind: &'static str,
    pipelines: UpstreamPipelines,
}

/// What an operation sends: the path and the body.
type Build<Op> = fn(&<Op as ProtocolOp>::Request, &UpstreamModel) -> (String, HttpRequestBody);

/// What it adds to the headers.
type Header<Op> = fn(&<Op as ProtocolOp>::Request) -> Option<(&'static str, String)>;

fn beta_header(beta: &[String]) -> Option<(&'static str, String)> {
    (!beta.is_empty()).then(|| ("anthropic-beta", beta.join(",")))
}

fn call<Op: ProtocolOp>(build: Build<Op>) -> Option<Handler<Op>>
where
    Op::Request: Sync,
    Op::Response: Send,
{
    call_with(build, |_| None)
}

fn call_with<Op: ProtocolOp>(build: Build<Op>, header: Header<Op>) -> Option<Handler<Op>>
where
    Op::Request: Sync,
    Op::Response: Send,
{
    Some(Arc::new(move |call: UpstreamCall<Op>| {
        Box::pin(async move {
            let sent = build(&call.request, &call.model);
            send(&call, &call.request, sent, header(&call.request)).await
        })
    }))
}

/// `buildMockHttpRequest` and what decodes the answer to it.
async fn send<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    request: &Op::Request,
    (path, body): (String, HttpRequestBody),
    header: Option<(&'static str, String)>,
) -> Exchange<OperationOk<Op::Response>> {
    let config = &call.upstream.config;
    let mut headers = HttpHeaders::new();
    if matches!(body, HttpRequestBody::Json(_)) {
        headers.append("content-type", "application/json");
    }
    if let Some(key) = config["apiKey"].as_str() {
        headers.append("authorization", format!("Bearer {key}"));
    }
    if let Some((name, value)) = header {
        headers.append(name, value);
    }
    let outbound = OutboundHttpRequest {
        url: join_base_and_path(config["baseUrl"].as_str().unwrap(), &path),
        method: "POST",
        headers,
        body,
    };
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    Exchange {
        outcome: sent
            .outcome
            .and_then(|response| decode_response::<Op>(request, &call.model, response)),
        dial_started_at: sent.dial_started_at,
    }
}

async fn send_responses(
    call: &UpstreamCall<ops::OpenAIResponses>,
    request: ResponsesRequest,
) -> Exchange<OperationOk<EventStream>> {
    let sent = if request.action == ResponsesAction::Compact {
        let body = to_compact_payload(request.payload.as_object().unwrap());
        let body = HttpRequestBody::Json(json(&body.into(), &call.model).into());
        ("/responses/compact".to_owned(), body)
    } else {
        ("/responses".to_owned(), streamed(&request.payload, &call.model))
    };
    send(call, &request, sent, None).await
}

/// The conversations of a mock upstream that keeps responses go on from there.
fn responses() -> Option<Handler<ops::OpenAIResponses>> {
    Some(Arc::new(|call: UpstreamCall<ops::OpenAIResponses>| {
        Box::pin(async move {
            if call.request.action == ResponsesAction::Compact {
                return send_responses(&call, call.request.clone()).await;
            }
            let config = &call.upstream.config;
            let url = join_base_and_path(config["baseUrl"].as_str().unwrap(), "/responses");
            let scope = serde_json::json!([url, config["apiKey"].as_str().unwrap_or_default()]);
            let retention = config["openaiResponsesRetentionSeconds"].as_i64().unwrap_or(0);
            let is_kept = call.model.options.openai_responses_store != ResponsesStore::ForceFalse;
            let known = &call;
            let mut answered = manage_responses_session(SessionCall {
                services: &call.services,
                upstream: &call.upstream,
                model: &call.model,
                payload: &call.request.payload,
                retention_seconds: if is_kept { retention } else { 0 },
                scope_key: scope.to_string(),
                allows_web_socket: false,
                send_http: &|payload| {
                    let action = ResponsesAction::Generate;
                    Box::pin(send_responses(known, ResponsesRequest { payload, action }))
                },
                send_web_socket: &|_, _| unreachable!(),
            })
            .await;
            if let (Some(answer), Some(interrupt), Ok(ok)) = (
                config["interrupted"].as_str(),
                &call.services.graceful_interrupt,
                &mut answered.outcome,
            ) {
                let body = std::mem::replace(&mut ok.body, Box::pin(futures_util::stream::empty()));
                ok.body = interruptible(body, interrupt.register(), answer.to_owned());
            }
            answered
        })
    }))
}

/// `events` of an upstream that can end them early: what it says when it is
/// asked to is `answer`.
fn interruptible(
    mut events: EventStream,
    mut asked: tokio::sync::oneshot::Receiver<InterruptRequest>,
    answer: String,
) -> EventStream {
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                Ok(request) = &mut asked, if !asked.is_terminated() => match answer.as_str() {
                    "rejected" => request.send(InterruptAnswer::Rejected).unwrap(),
                    "accepted" => {
                        request.send(InterruptAnswer::Accepted).unwrap();
                        wait(2).await;
                        let event = r#"{"type":"response.incomplete","sequence_number":4,"response":{"id":"up","object":"response","status":"incomplete","output":[],"incomplete_details":{"reason":"interrupted"}}}"#;
                        let _ = sender.send(Ok(floway_json::parse(event).unwrap())).await;
                        return;
                    }
                    "accepted and forgotten" => request.send(InterruptAnswer::Accepted).unwrap(),
                    _ => {
                        wait(100).await;
                        drop(request);
                    }
                },
                event = events.next() => {
                    let Some(event) = event else { return };
                    if sender.send(event).await.is_err() {
                        return;
                    }
                }
                () = sender.closed() => return,
            }
        }
    });
    Box::pin(futures_util::stream::unfold(receiver, |mut receiver| async move {
        Some((receiver.recv().await?, receiver))
    }))
}

/// `payload` for the model as the upstream calls it.
fn json(payload: &Json, model: &UpstreamModel) -> JsonObject {
    let mut body = payload.as_object().unwrap().clone();
    body.set("model", Json::from(model.upstream_model_id.as_str()));
    body
}

/// The same with a stream for an answer.
fn streamed(payload: &Json, model: &UpstreamModel) -> HttpRequestBody {
    let mut body = payload.as_object().unwrap().clone();
    body.set("stream", true);
    HttpRequestBody::Json(json(&body.into(), model).into())
}

fn mock_pipelines() -> UpstreamPipelines {
    UpstreamPipelines {
        alpha_search: call::<ops::AlphaSearch>(|payload, model| {
            (
                "/alpha/search".into(),
                HttpRequestBody::Json(json(payload, model).into()),
            )
        }),
        openai_chat_completions: call::<ops::OpenAIChatCompletions>(|payload, model| {
            ("/chat/completions".into(), streamed(payload, model))
        }),
        anthropic_messages: call_with::<ops::AnthropicMessages>(
            |request, model| ("/messages".into(), streamed(&request.payload, model)),
            |request| beta_header(&request.anthropic_beta),
        ),
        anthropic_messages_count_tokens: call_with::<ops::AnthropicMessagesCountTokens>(
            |request, model| {
                let body = json(&request.payload, model);
                ("/messages/count_tokens".into(), HttpRequestBody::Json(body.into()))
            },
            |request| beta_header(&request.anthropic_beta),
        ),
        gemini_generate_content: call::<ops::GeminiGenerateContent>(|payload, model| {
            let path = format!("/models/{}:streamGenerateContent?alt=sse", model.upstream_model_id);
            (path, HttpRequestBody::Json(payload.clone()))
        }),
        gemini_generate_content_count_tokens: call::<ops::GeminiGenerateContentCountTokens>(|payload, model| {
            let model = &model.upstream_model_id;
            let mut request = payload.as_object().unwrap().clone();
            request.set("model", format!("models/{model}"));
            let mut body = JsonObject::new();
            body.set("generateContentRequest", request);
            (
                format!("/models/{model}:countTokens"),
                HttpRequestBody::Json(body.into()),
            )
        }),
        openai_responses: responses(),
        openai_completions: call::<ops::OpenAICompletions>(|payload, model| {
            (
                "/completions".into(),
                HttpRequestBody::Json(json(payload, model).into()),
            )
        }),
        openai_embeddings: call::<ops::OpenAIEmbeddings>(|payload, model| {
            ("/embeddings".into(), HttpRequestBody::Json(json(payload, model).into()))
        }),
        openai_images_generations: call::<ops::OpenAIImagesGenerations>(|payload, model| {
            (
                "/images/generations".into(),
                HttpRequestBody::Json(json(payload, model).into()),
            )
        }),
        openai_images_edits: call::<ops::OpenAIImagesEdits>(|request, model| {
            ("/images/edits".into(), request.serialize(&model.upstream_model_id))
        }),
        openai_audio_transcriptions: call::<ops::OpenAIAudioTranscriptions>(|request, model| {
            let body = request.serialize(Some(&model.upstream_model_id));
            ("/audio/transcriptions".into(), body)
        }),
        rerank: call::<ops::Rerank>(|request, model| {
            let target = model.require_rerank_target().unwrap();
            let path = target.path.as_deref().unwrap_or(target.protocol.default_path());
            let body = request.serialize(target.protocol, &model.upstream_model_id).unwrap();
            (path.into(), HttpRequestBody::Json(body.into()))
        }),
        decision: call::<ops::Decision>(|request, model| {
            let target = model.require_decision_target().unwrap();
            let path = target.path.as_deref().unwrap_or(target.protocol.default_path());
            let body = request.serialize(target.protocol, &model.upstream_model_id).unwrap();
            (path.into(), HttpRequestBody::Json(body.into()))
        }),
    }
}

impl Upstream for MockUpstream {
    fn kind(&self) -> &'static str {
        self.kind
    }

    fn default_options(&self) -> UpstreamOptionValues {
        UpstreamOptionValues::default()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode {
        UpstreamCatalogMode::Hybrid
    }

    fn pipelines(&self) -> &UpstreamPipelines {
        &self.pipelines
    }

    fn get_models<'c>(
        &'c self,
        _: &'c UpstreamRecord,
        _: &'c [UpstreamModelConfig],
        _: UpstreamAccess,
    ) -> BoxFuture<'c, anyhow::Result<Vec<UpstreamModel>>> {
        unreachable!()
    }
}

/// Only what `is_outside` is there outside.
struct Outside(Upstreams);

impl Fetcher for Outside {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        if is_outside(&request.url) {
            return self.0.direct_fetch(request);
        }
        Box::pin(missing().respond())
    }
}

/// A client's end of a WebSocket.
pub type Connection = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

pub struct Server {
    pub env: Arc<Env>,
    pub repo: Repo,
    pub script: Arc<Script>,
    pub dumps: Dumps,
    pub app: Router,
    _files: tempfile::TempDir,
}

/// Those of the vendor packages.
pub fn vendors() -> Vec<Arc<dyn Upstream>> {
    vec![
        Arc::new(floway_upstream_azure::AzureUpstream::default()),
        Arc::new(floway_upstream_chatgpt::ChatGPTUpstream::default()),
        Arc::new(floway_upstream_cloudflare::CloudflareUpstream::default()),
        Arc::new(floway_upstream_copilot::CopilotUpstream::default()),
        Arc::new(floway_upstream_custom::CustomUpstream::default()),
        Arc::new(floway_upstream_kimi_code::KimiCodeUpstream::default()),
        Arc::new(floway_upstream_ollama::OllamaUpstream::default()),
        Arc::new(floway_upstream_vertex::VertexUpstream::default()),
    ]
}

impl Server {
    /// With what `setup` writes into the database.
    pub async fn new(setup: String) -> Self {
        let upstream = |kind, pipelines| Arc::new(MockUpstream { kind, pipelines }) as Arc<dyn Upstream>;
        let upstreams = vec![
            upstream("custom", mock_pipelines()),
            upstream("copilot", UpstreamPipelines::default()),
        ];
        Self::with(upstreams, setup).await
    }

    pub async fn with(upstreams: Vec<Arc<dyn Upstream>>, setup: String) -> Self {
        let db = SqlDatabase::open_in_memory().unwrap();
        let migrated = db.call(move |conn| {
            apply_migrations(conn, &MigrationSource::Embedded)?;
            Ok(conn.execute_batch(&setup)?)
        });
        migrated.await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let (env, script) = (Arc::new(Env::default()), Arc::new(Script::default()));
        let repo = Repo::new(db, FileStore::open(directory.path()).unwrap(), env.clone());
        let dumps = Dumps {
            store: DumpStore::new(repo.clone()),
            broker: DumpBroker::default(),
        };
        let app = data_plane_routes(Arc::new(Environment {
            repo: repo.clone(),
            files: Arc::new(repo.files().clone()),
            auth: Auth::new(repo.clone(), None, false),
            upstreams: UpstreamRegistry::new(upstreams),
            dial: DialEnvironment {
                repo: repo.clone(),
                transport: Arc::new(Upstreams(script.clone())),
                runtime_location: Some("LOCAL".into()),
            },
            external: Arc::new(Outside(Upstreams(script.clone()))),
            external_resources: Arc::new(Outside(Upstreams(script.clone()))),
            images: Arc::new(MockImages),
            dumps: dumps.clone(),
            codex_catalogs: CodexCatalogs::default(),
            sticky_sessions: Default::default(),
            runtime_location: "LOCAL".into(),
        }));
        Self {
            env,
            repo,
            script,
            dumps,
            app,
            _files: directory,
        }
    }

    pub async fn sql(&self, sql: String) {
        let run = self.repo.call(move |repo| Ok(repo.conn.execute_batch(&sql)?));
        run.await.unwrap();
    }

    pub async fn request(&self, request: http::Request<Body>) -> axum::response::Response {
        tower::ServiceExt::oneshot(self.app.clone(), request).await.unwrap()
    }

    /// Opens a WebSocket, unless the server does not want to.
    pub async fn connect(
        &self,
        request: http::Request<Body>,
    ) -> (http::Response<hyper::body::Incoming>, Option<Connection>) {
        let (near, far) = tokio::io::duplex(1 << 20);
        let service = TowerToHyperService::new(self.app.clone());
        let served = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(far), service);
        tokio::spawn(served.with_upgrades());
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(near)).await.unwrap();
        tokio::spawn(connection.with_upgrades());
        let mut response = sender.send_request(request).await.unwrap();
        if response.status() != http::StatusCode::SWITCHING_PROTOCOLS {
            return (response, None);
        }
        let upgraded = TokioIo::new(hyper::upgrade::on(&mut response).await.unwrap());
        let socket = WebSocketStream::from_raw_socket(upgraded, Role::Client, None).await;
        (response, Some(socket))
    }

    /// Until everything requests started is over.
    pub async fn settle(&self) {
        self.settle_but(0).await;
    }

    /// The same while so many connections are open.
    pub async fn settle_but(&self, connections: usize) {
        let metrics = tokio::runtime::Handle::current().metrics();
        // Each WebSocket of an upstream has a task that reads it.
        while metrics.num_alive_tasks() > connections + self.script.sockets.load(Ordering::Relaxed) {
            tokio::time::sleep(std::time::Duration::from_micros(200)).await;
        }
    }
}
