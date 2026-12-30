//! What this server alone does with Workers AI: the listing, the hosted models
//! at `/ai/run`, models of other providers, and the headers for caches and AI
//! Gateways. Answers have the shapes of Cloudflare's documentation.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::Result;
use bytes::Bytes;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse, RequestBody, ResponseBody, WebSocketDialer,
    read_replayable_body,
};
use floway_json::{Json, JsonObject, json};
use floway_platform::FileStore;
use floway_protocols::common::{BufferedHttpBody, FileContent, PartValue, UploadedFile};
use floway_protocols::decision::DecisionProtocol;
use floway_protocols::openai_audio::TranscriptionRequest;
use floway_protocols::openai_images::{ImagesEditsRequest, ImagesEditsSource};
use floway_protocols::rerank::RerankProtocol;
use floway_translate::decision::parse_decision_request;
use floway_translate::rerank::parse_rerank_request;
use floway_upstream_cloudflare::{CloudflareUpstream, KIND, check_has_models};
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::ops::{self, MessagesRequest, ProtocolOp, Reply, ResponsesAction, ResponsesRequest};
use floway_upstream_runtime::ops::{OperationResult, UpstreamCall};
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_runtime::services::{MutateState, UpstreamHttp, UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::models_field;
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::StreamExt as _;
use parking_lot::Mutex;
use serde_json::{Value, json as serde};
use tokio_util::task::TaskTracker;

struct Idle;

/// Notes which upstreams are switched off, with their versions.
#[derive(Default)]
struct Switches(Mutex<Vec<(String, i64)>>);

impl floway_images::ImageProcessor for Idle {
    fn compress_to_webp(&self, _: Bytes, _: Option<floway_images::ImageDimensions>) -> BoxFuture<'_, Result<Bytes>> {
        unreachable!()
    }
}

impl UpstreamRuntimeRepo for Idle {
    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }

    fn get_by_id(&self, _: &str) -> BoxFuture<'static, Result<Option<(UpstreamRecord, i64)>>> {
        unreachable!()
    }

    fn save_state(&self, _: &str, _: MutateState) -> BoxFuture<'static, Result<()>> {
        unreachable!()
    }

    fn disable(&self, _: &str, _: i64) -> BoxFuture<'static, Result<bool>> {
        unreachable!()
    }

    fn record_metric(&self, _: &str, _: UpstreamMetricIdentity, _: f64, _: i64) -> BoxFuture<'static, Result<()>> {
        unreachable!()
    }
}

impl UpstreamRuntimeRepo for Switches {
    fn now_ms(&self) -> i64 {
        Idle.now_ms()
    }

    fn get_by_id(&self, id: &str) -> BoxFuture<'static, Result<Option<(UpstreamRecord, i64)>>> {
        Idle.get_by_id(id)
    }

    fn save_state(&self, id: &str, mutate: MutateState) -> BoxFuture<'static, Result<()>> {
        Idle.save_state(id, mutate)
    }

    fn disable(&self, id: &str, version: i64) -> BoxFuture<'static, Result<bool>> {
        self.0.lock().push((id.to_owned(), version));
        Box::pin(async { Ok(true) })
    }

    fn record_metric(&self, _: &str, _: UpstreamMetricIdentity, _: f64, _: i64) -> BoxFuture<'static, Result<()>> {
        unreachable!()
    }
}

struct Sent {
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Sent {
    fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        let found = headers.find(|(header, _)| header.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn path(&self) -> &str {
        let path = self
            .url
            .strip_prefix("https://api.cloudflare.com/client/v4/accounts/account/ai");
        path.expect("a request to the account")
    }
}

/// Answers each request with the next answer, which has a type and a body.
#[derive(Default)]
struct Cloudflare {
    answers: Mutex<VecDeque<(u16, &'static str, Bytes)>>,
    sent: Mutex<Vec<Sent>>,
}

impl Cloudflare {
    fn answering(answers: impl IntoIterator<Item = Value>) -> Arc<Self> {
        let answers = answers.into_iter();
        let answers = answers.map(|answer| (200, "application/json", answer.to_string().into()));
        Self::sending(answers)
    }

    fn sending(answers: impl IntoIterator<Item = (u16, &'static str, Bytes)>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            sent: Mutex::default(),
        })
    }

    fn only(&self) -> Sent {
        let mut sent = std::mem::take(&mut *self.sent.lock());
        assert_eq!(sent.len(), 1);
        sent.remove(0)
    }
}

impl Fetcher for Cloudflare {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let body = match request.body {
                None => Vec::new(),
                Some(RequestBody::Bytes(bytes)) => bytes.into(),
                Some(RequestBody::Replayable(body)) => read_replayable_body(&*body).await?.into(),
            };
            self.sent.lock().push(Sent {
                url: request.url,
                headers: request.headers,
                body,
            });
            let (status, media_type, body) = self.answers.lock().pop_front().expect("an answer to every request");
            let mut headers = http::HeaderMap::new();
            headers.insert("content-type", http::HeaderValue::from_static(media_type));
            Ok(HttpResponse {
                status,
                status_text: String::new(),
                headers,
                body: ResponseBody::from_stream(Box::pin(futures_util::stream::once(async move { Ok(body) }))),
            })
        })
    }
}

struct Http(Arc<Cloudflare>);

impl UpstreamHttp for Http {
    fn fetcher(&self, _: &UpstreamSnapshot) -> Arc<dyn Fetcher> {
        self.0.clone()
    }

    fn web_socket_dialer(&self, _: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer> {
        unreachable!()
    }
}

fn record(more: Value) -> UpstreamRecord {
    let mut config = serde!({ "accountId": "account", "apiKey": "a token" });
    let fields = config.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    UpstreamRecord {
        id: "up".to_owned(),
        name: "Workers AI".to_owned(),
        kind: KIND.to_owned(),
        enabled: true,
        usage_refresh_interval_minutes: 0,
        config,
        state: Value::Null,
        sort_order: 0,
        created_at: "2026-12-30T00:00:00.000Z".to_owned(),
        updated_at: "2026-12-30T00:00:00.000Z".to_owned(),
        option_overrides: Default::default(),
        disabled_public_model_ids: Vec::new(),
        proxy_fallback_list: Vec::new(),
        model_prefix: None,
        hue: 0,
    }
}

struct Client {
    record: UpstreamRecord,
    version: i64,
    headers: HttpHeaders,
    upstream: CloudflareUpstream,
    repo: Arc<dyn UpstreamRuntimeRepo>,
}

impl Client {
    fn new() -> Self {
        Self {
            record: record(serde!({})),
            version: 1,
            headers: HttpHeaders::new(),
            upstream: CloudflareUpstream::default(),
            repo: Arc::new(Idle),
        }
    }

    async fn ask<Op: ProtocolOp>(
        &self,
        cloudflare: &Arc<Cloudflare>,
        model: UpstreamModel,
        request: Op::Request,
    ) -> OperationResult<Op::Response> {
        let files = tempfile::tempdir().unwrap();
        let background = TaskTracker::new();
        let handler = Op::handler(self.upstream.pipelines()).expect("an operation of Cloudflare");
        let call = UpstreamCall::<Op> {
            upstream: Arc::new(UpstreamSnapshot::new(&self.record, self.version)),
            model: Arc::new(model),
            headers: Arc::new(self.headers.clone()),
            request,
            services: UpstreamServices {
                http: Arc::new(Http(cloudflare.clone())),
                capture: None,
                repo: self.repo.clone(),
                files: Arc::new(FileStore::open(files.path()).unwrap()),
                images: Arc::new(Idle),
                web_sockets: None,
                graceful_interrupt: None,
                responses_session: None,
                background: background.clone(),
            },
        };
        let outcome = handler(call).await.outcome;
        background.close();
        background.wait().await;
        outcome
    }
}

/// The status and the parameter of a refusal by this server.
fn refused<T>(result: OperationResult<T>) -> (u16, String) {
    match result {
        Err(OperationError::Protocol { head, error }) => {
            let param = error.get("error").and_then(|error| error.get("param"));
            (head.status, param.and_then(Json::as_str).unwrap_or_default().to_owned())
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("an answer"),
    }
}

fn listed(name: &str, task: &str, properties: Value) -> Value {
    serde!({
        "name": name,
        "task": { "id": "a task", "name": task, "description": "" },
        "properties": properties,
        "created_at": "2025-08-05 10:27:29.131",
        "deprecated": false,
    })
}

async fn models(record: &UpstreamRecord, manual: Value, cloudflare: &Arc<Cloudflare>) -> Vec<Value> {
    let manual = models_field(Some(&manual), "Cloudflare").unwrap();
    let access = UpstreamAccess {
        fetcher: cloudflare.clone(),
        repo: Arc::new(Idle),
    };
    let models = CloudflareUpstream::default().get_models(record, &manual, access).await;
    models
        .unwrap()
        .iter()
        .map(|model| serde_json::to_value(model).unwrap())
        .collect()
}

#[tokio::test]
async fn lists_the_hosted_models_that_floway_can_serve() {
    let rate = |unit: &str, price: f64| serde!({ "unit": unit, "price": price, "currency": "USD" });
    let glm = serde!([
        { "property_id": "context_window", "value": "1048576" },
        { "property_id": "reasoning", "value": "true" },
        { "property_id": "vision", "value": "true" },
        { "property_id": "reasoning_effort", "value": {
            "supported_efforts": ["max", "high", "none"], "default_effort": "max", "mandatory": false,
        } },
        { "property_id": "price", "value": [
            rate("per M input tokens", 1.4),
            rate("per M output tokens", 4.4),
            rate("per M cached input tokens", 0.26),
        ] },
    ]);
    let whisper = serde!([{ "property_id": "price", "value": [rate("per audio minute", 0.0006)] }]);
    let mut gone = listed("@cf/meta/gone", "Text Generation", serde!([]));
    gone["deprecated"] = true.into();
    let first = serde!({ "success": true, "result": [
        listed("@cf/zai-org/glm-5.3", "Text Generation", glm),
        listed("@cf/meta/stated", "Text Generation", serde!([])),
        gone,
        listed("@cf/baai/bge-m3", "Text Embeddings", serde!([])),
        listed("@cf/baai/bge-reranker-base", "Text Classification", serde!([])),
        listed("@cf/huggingface/distilbert-sst-2-int8", "Text Classification", serde!([])),
        listed("@cf/cloudflare/clef-flash", "Text Generation", serde!([])),
        listed("@cf/cloudflare/clairic", "Text Generation", serde!([])),
        listed("@cf/openai/whisper", "Automatic Speech Recognition", whisper),
        listed("@cf/deepgram/flux", "Automatic Speech Recognition", serde!([])),
        listed("@cf/deepgram/aura-1", "Text-to-Speech", serde!([])),
    ] });
    let second = serde!({ "success": true, "result": [
        listed("@cf/black-forest-labs/flux-1-schnell", "Text-to-Image", serde!([])),
        listed("@cf/black-forest-labs/flux-2-dev", "Text-to-Image", serde!([])),
    ] });
    let cloudflare = Cloudflare::answering([first, second.clone(), second]);
    let record = record(serde!({ "modelsFetch": { "enabled": true } }));
    let manual = serde!([{
        "upstreamModelId": "@cf/meta/stated",
        "publicModelId": "clef-flash",
        "endpoints": { "openaiChatCompletions": {} },
    }]);
    let models = models(&record, manual, &cloudflare).await;

    let shown: Vec<_> = models
        .iter()
        .map(|model| {
            let endpoints = model["endpoints"].as_object().unwrap().keys();
            (
                model["id"].as_str().unwrap(),
                endpoints.cloned().collect::<Vec<_>>().join(" "),
            )
        })
        .collect();
    let chat = "openaiChatCompletions".to_owned();
    assert_eq!(
        shown,
        [
            ("clef-flash", chat.clone()),
            ("glm-5.3", chat),
            ("bge-m3", "openaiEmbeddings".to_owned()),
            ("bge-reranker-base", "rerank".to_owned()),
            // The operator calls another model `clef-flash`.
            ("@cf/cloudflare/clef-flash", "decision".to_owned()),
            ("whisper", "openaiAudioTranscriptions".to_owned()),
            ("flux-1-schnell", "openaiImagesGenerations".to_owned()),
            ("flux-2-dev", "openaiImagesGenerations openaiImagesEdits".to_owned()),
        ]
    );
    let glm = &models[1];
    assert_eq!(glm["owned_by"], "zai-org");
    assert_eq!(glm["created"], 1_754_389_649.0);
    assert_eq!(glm["limits"]["max_context_window_tokens"], 1_048_576.0);
    assert_eq!(glm["upstreamData"]["upstreamModelId"], "@cf/zai-org/glm-5.3");
    let reasoning = &glm["generation"]["reasoning"];
    assert_eq!(
        reasoning["effort"],
        serde!({ "supported": ["max", "high"], "default": "max" })
    );
    let text = glm.to_string();
    for rate in ["0.0000014", "0.0000044", "0.00000026"] {
        assert!(text.contains(&format!("\"{rate}\"")), "{text}");
    }
    // 0.0006 dollars a minute.
    assert!(models[5].to_string().contains("\"0.00001\""), "{}", models[5]);

    let sent = cloudflare.sent.lock();
    let paths: Vec<_> = sent.iter().map(Sent::path).collect();
    assert_eq!(
        paths,
        [1, 2, 3].map(|page| format!("/models/search?per_page=100&page={page}"))
    );
    assert_eq!(sent[0].header("authorization"), Some("Bearer a token"));
}

#[tokio::test]
async fn asks_for_no_listing_unless_told_to() {
    let manual = serde!([{ "upstreamModelId": "@cf/meta/stated", "endpoints": { "openaiChatCompletions": {} } }]);
    let cloudflare = Arc::new(Cloudflare::default());
    assert_eq!(models(&record(serde!({})), manual, &cloudflare).await.len(), 1);

    let is_checked = |more: Value, models: &Value| {
        let models = models_field(Some(models), "Cloudflare").unwrap();
        check_has_models(&record(more).config, &models)
    };
    let one = serde!([{ "upstreamModelId": "@cf/meta/stated", "endpoints": { "openaiChatCompletions": {} } }]);
    is_checked(serde!({}), &one).unwrap();
    is_checked(serde!({ "modelsFetch": { "enabled": true } }), &serde!([])).unwrap();
    let error = is_checked(serde!({}), &serde!([])).unwrap_err();
    assert!(
        error.to_string().contains("models must be a non-empty array"),
        "{error}"
    );
}

fn chat() -> (u16, &'static str, Bytes) {
    let chunk = serde!({
        "id": "1", "object": "chat.completion.chunk", "created": 1, "model": "m",
        "choices": [{ "index": 0, "delta": { "content": "Hi" }, "finish_reason": "stop" }],
    });
    (
        200,
        "text/event-stream",
        format!("data: {chunk}\n\ndata: [DONE]\n\n").into(),
    )
}

async fn chat_request(client: &Client, model: &str, payload: Json) -> Sent {
    let cloudflare = Cloudflare::sending([chat()]);
    let model = UpstreamModel::listed(model);
    let answer = client
        .ask::<ops::OpenAIChatCompletions>(&cloudflare, model, payload)
        .await;
    let events: Vec<_> = answer.unwrap().body.collect().await;
    assert!(events.iter().all(|event| event.is_ok()));
    cloudflare.only()
}

#[tokio::test]
async fn keeps_conversations_where_their_prompt_is_cached() {
    let messages = || json!([json!({ "role": "user", "content": "Hi" })]);
    let mut client = Client::new();
    let unnamed = chat_request(&client, "@cf/zai-org/glm-5.3", json!({ "messages": messages() })).await;
    assert_eq!(unnamed.path(), "/v1/chat/completions");
    assert_eq!(unnamed.header("x-session-affinity"), None);
    assert_eq!(unnamed.header("cf-aig-gateway-id"), None);

    let keyed = || json!({ "messages": messages(), "prompt_cache_key": "a conversation" });
    let first = chat_request(&client, "@cf/zai-org/glm-5.3", keyed()).await;
    let session = first.header("x-session-affinity").unwrap();
    assert!(session.starts_with("ses_") && session.len() == 36 && !first.text().contains(session));
    let again = chat_request(&client, "@cf/zai-org/glm-5.3", keyed()).await;
    assert_eq!(again.header("x-session-affinity"), Some(session));

    client.headers.set("x-claude-code-session-id", "another conversation");
    let other = chat_request(&client, "@cf/zai-org/glm-5.3", json!({ "messages": messages() })).await;
    assert!(other.header("x-session-affinity").is_some_and(|other| other != session));
    let foreign = chat_request(&client, "openai/gpt-6", json!({ "messages": messages() })).await;
    assert_eq!(foreign.header("x-session-affinity"), None);

    client.record = record(serde!({ "gatewayId": "a-gateway" }));
    let through = chat_request(&client, "openai/gpt-6", json!({ "messages": messages() })).await;
    assert_eq!(through.header("cf-aig-gateway-id"), Some("a-gateway"));
}

#[tokio::test]
async fn sends_messages_and_streamed_responses_of_other_providers() {
    let client = Client::new();
    let events = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let cloudflare = Cloudflare::sending([(200, "text/event-stream", events.into())]);
    let request = MessagesRequest {
        payload: json!({ "messages": json!([json!({ "role": "user", "content": "Hi" })]) }),
        anthropic_beta: vec!["a-beta".to_owned()],
    };
    let model = UpstreamModel::listed("anthropic/claude-sonnet-5-6");
    let answer = client.ask::<ops::AnthropicMessages>(&cloudflare, model, request).await;
    assert_eq!(answer.unwrap().body.count().await, 1);
    let sent = cloudflare.only();
    assert_eq!(sent.path(), "/v1/messages");
    assert_eq!(sent.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(sent.header("anthropic-beta"), Some("a-beta"));
    assert_eq!(sent.json()["model"], "anthropic/claude-sonnet-5-6");
    assert_eq!(sent.json()["stream"], true);

    for (model, streams) in [("openai/gpt-6", true), ("@cf/openai/gpt-oss-120b", false)] {
        let cloudflare = Cloudflare::sending([(400, "application/json", "{}".into())]);
        let request = ResponsesRequest {
            action: ResponsesAction::Generate,
            payload: json!({ "input": "Hi" }),
        };
        let model = UpstreamModel::listed(model);
        let answer = client.ask::<ops::OpenAIResponses>(&cloudflare, model, request).await;
        assert!(answer.is_err());
        assert_eq!(cloudflare.only().json()["stream"], streams);
    }
}

fn parameters(value: Json) -> JsonObject {
    value.as_object().unwrap().clone()
}

fn pictures(answer: OperationResult<Reply<Json, ops::FramedEvent>>) -> Vec<String> {
    let Reply::Body(body) = answer.unwrap().body else {
        panic!("a stream");
    };
    let data = body.get("data").and_then(Json::as_array).unwrap().iter();
    data.map(|image| image.get("b64_json").and_then(Json::as_str).unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn draws_pictures() {
    let client = Client::new();
    let ask = async |cloudflare: &Arc<Cloudflare>, model: &str, request: Json| {
        let model = UpstreamModel::listed(model);
        client
            .ask::<ops::OpenAIImagesGenerations>(cloudflare, model, request)
            .await
    };
    let image = |image: &str| serde!({ "result": { "image": image }, "success": true });
    let schnell = "@cf/black-forest-labs/flux-1-schnell";

    let cloudflare = Cloudflare::answering([image("QQ=="), image("Qg==")]);
    let request = json!({ "prompt": "A cat", "n": 2.0, "size": "1024x1024", "quality": "high" });
    let drawn = pictures(ask(&cloudflare, schnell, request).await);
    assert_eq!(drawn, ["QQ==", "Qg=="]);
    let sent = std::mem::take(&mut *cloudflare.sent.lock());
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].path(), "/run/@cf/black-forest-labs/flux-1-schnell");
    assert_eq!(sent[0].json(), serde!({ "prompt": "A cat" }));

    // Phoenix answers with the picture itself.
    let cloudflare = Cloudflare::sending([(200, "image/jpeg", Bytes::from_static(b"\xff\xd8"))]);
    let request = json!({ "prompt": "A cat", "size": "1536x1024", "seed": 7.0 });
    let drawn = pictures(ask(&cloudflare, "@cf/leonardo/phoenix-1.0", request).await);
    assert_eq!(drawn, ["/9g="]);
    let sent = cloudflare.only().json();
    assert_eq!(sent["width"], 1536.0);
    assert_eq!(sent["height"], 1024.0);
    assert_eq!(sent["seed"], 7);

    let cloudflare = Cloudflare::answering([image("QQ==")]);
    let request = json!({ "prompt": "A cat", "size": "512x512" });
    pictures(ask(&cloudflare, "@cf/black-forest-labs/flux-2-dev", request).await);
    let sent = cloudflare.only();
    let media_type = sent.header("content-type").unwrap();
    assert!(media_type.starts_with("multipart/form-data; boundary="), "{media_type}");
    assert!(sent.text().contains("name=\"width\"\r\n\r\n512\r\n"), "{}", sent.text());

    let nothing = Arc::new(Cloudflare::default());
    let bad = [
        (json!({ "prompt": "A cat", "n": 11.0 }), "n"),
        (json!({ "prompt": "A cat", "size": "large" }), "size"),
    ];
    for (request, param) in bad {
        assert_eq!(refused(ask(&nothing, schnell, request).await), (400, param.to_owned()));
    }
}

#[tokio::test]
async fn draws_by_pictures() {
    let client = Client::new();
    let ask = async |cloudflare: &Arc<Cloudflare>, model: &str, request: ImagesEditsRequest| {
        let model = UpstreamModel::listed(model);
        client.ask::<ops::OpenAIImagesEdits>(cloudflare, model, request).await
    };
    let source = || {
        ImagesEditsSource::Upload(UploadedFile {
            name: "cat.png".to_owned(),
            media_type: "image/png".to_owned(),
            content: FileContent::Bytes(Bytes::from_static(b"a cat")),
        })
    };
    let edit = |count: usize| ImagesEditsRequest {
        images: (0..count).map(|_| source()).collect(),
        mask: None,
        parameters: parameters(json!({ "prompt": "Add a hat", "n": "1" })),
    };
    let klein = "@cf/black-forest-labs/flux-2-klein-4b";

    let cloudflare = Cloudflare::answering([serde!({ "result": { "image": "QQ==" } })]);
    assert_eq!(pictures(ask(&cloudflare, klein, edit(2)).await), ["QQ=="]);
    let sent = cloudflare.only().text();
    for part in [
        "name=\"prompt\"",
        "name=\"input_image_0\"",
        "name=\"input_image_1\"",
        "a cat",
    ] {
        assert!(sent.contains(part), "{part} in {sent}");
    }

    let nothing = Arc::new(Cloudflare::default());
    let refusal = refused(ask(&nothing, "@cf/leonardo/lucid-origin", edit(1)).await);
    assert_eq!(refusal, (400, "model".to_owned()));
    assert_eq!(refused(ask(&nothing, klein, edit(5)).await), (400, "image".to_owned()));
    let masked = ImagesEditsRequest {
        mask: Some(source()),
        ..edit(1)
    };
    assert_eq!(refused(ask(&nothing, klein, masked).await), (400, "mask".to_owned()));
    let mut linked = edit(1);
    let link = parameters(json!({ "image_url": "https://example.com/cat.png" }));
    linked.images = vec![ImagesEditsSource::Reference(link)];
    assert_eq!(refused(ask(&nothing, klein, linked).await), (400, "image".to_owned()));
}

#[tokio::test]
async fn hears_audio() {
    let client = Client::new();
    let ask = async |model: &str, answer: Value| {
        let cloudflare = Cloudflare::answering([answer]);
        let file = UploadedFile {
            name: "speech.mp3".to_owned(),
            media_type: "audio/mpeg".to_owned(),
            content: FileContent::Bytes(Bytes::from_static(b"speech")),
        };
        let request = TranscriptionRequest {
            entries: vec![
                ("file".to_owned(), PartValue::File(file)),
                ("language".to_owned(), PartValue::Text("en".to_owned())),
                ("prompt".to_owned(), PartValue::Text("Floway".to_owned())),
            ],
        };
        let model = UpstreamModel::listed(model);
        let answer = client
            .ask::<ops::OpenAIAudioTranscriptions>(&cloudflare, model, request)
            .await;
        let Reply::Body(BufferedHttpBody::Json(answer)) = answer.unwrap().body else {
            panic!("no JSON");
        };
        let answer: Value = serde_json::from_str(&answer.stringify().unwrap()).unwrap();
        (cloudflare.only(), answer)
    };

    let answer = serde!({ "result": { "text": "Hi", "transcription_info": { "duration": 1.5 } } });
    let (sent, heard) = ask("@cf/openai/whisper-large-v3-turbo", answer).await;
    assert_eq!(
        sent.json(),
        serde!({ "audio": "c3BlZWNo", "language": "en", "initial_prompt": "Floway" })
    );
    assert_eq!(
        heard,
        serde!({ "text": "Hi", "usage": { "type": "duration", "seconds": 1.5 } })
    );

    let nova = serde!({ "channels": [{ "alternatives": [{ "transcript": "Hello", "confidence": 1 }] }] });
    let (sent, heard) = ask("@cf/deepgram/nova-3", serde!({ "result": { "results": nova } })).await;
    assert_eq!(sent.body, b"speech");
    assert_eq!(sent.header("content-type"), Some("audio/mpeg"));
    assert_eq!(heard, serde!({ "text": "Hello" }));
}

/// The one model that the listing makes of an entry.
async fn listed_model(name: &str, task: &str) -> UpstreamModel {
    let listing = || serde!({ "result": [listed(name, task, serde!([]))] });
    let cloudflare = Cloudflare::answering([listing(), listing()]);
    let access = UpstreamAccess {
        fetcher: cloudflare,
        repo: Arc::new(Idle),
    };
    let record = record(serde!({ "modelsFetch": { "enabled": true } }));
    let models = CloudflareUpstream::default().get_models(&record, &[], access).await;
    models.unwrap().remove(0)
}

#[tokio::test]
async fn asks_models_as_they_want_to_be_asked() {
    let client = Client::new();
    let answer = serde!({
        "id": "1", "object": "chat.completion", "created": 1, "model": "m",
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": "safe" }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3 },
    });
    let cloudflare = Cloudflare::answering([answer]);
    let request = json!({
        "messages": json!([json!({ "role": "user", "content": "Hi" })]),
        "stream": true,
        "stream_options": json!({ "include_usage": true }),
    });
    let guard = UpstreamModel::listed("@cf/meta/llama-guard-3-8b");
    let answer = client
        .ask::<ops::OpenAIChatCompletions>(&cloudflare, guard, request)
        .await;
    let chunks: Vec<_> = answer
        .unwrap()
        .body
        .map(|chunk| chunk.unwrap().stringify().unwrap())
        .collect()
        .await;
    let chunks: Vec<Value> = chunks
        .iter()
        .map(|chunk| serde_json::from_str(chunk).unwrap())
        .collect();
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0]["object"], "chat.completion.chunk");
    assert_eq!(chunks[0]["choices"][0]["delta"]["content"], "safe");
    assert_eq!(chunks[1]["usage"]["total_tokens"], 3);
    let sent = cloudflare.only().json();
    assert!(sent.get("stream").is_none() && sent.get("stream_options").is_none());

    let list = serde!({ "object": "list", "data": [{ "index": 0, "object": "embedding", "embedding": [0.5] }] });
    let cloudflare = Cloudflare::answering([serde!({ "result": list, "success": true }), list.clone()]);
    for (model, path) in [
        ("@cf/google/embeddinggemma-2", "/run/@cf/google/embeddinggemma-2"),
        ("@cf/baai/bge-m3", "/v1/embeddings"),
    ] {
        let request = json!({ "model": "m", "input": "Hi" });
        let model = UpstreamModel::listed(model);
        let answer = client.ask::<ops::OpenAIEmbeddings>(&cloudflare, model, request).await;
        let answer: Value = serde_json::from_str(&answer.unwrap().body.stringify().unwrap()).unwrap();
        assert_eq!(answer, list);
        assert_eq!(cloudflare.only().path(), path);
    }
}

#[tokio::test]
async fn ranks_documents() {
    let cloudflare = Cloudflare::answering([serde!({
        "result": { "response": [{ "id": 1, "score": 0.9 }, { "id": 0, "score": 0.1 }] },
        "success": true,
    })]);
    let body = json!({ "model": "m", "query": "Which?", "documents": json!(["one", "two"]), "top_n": 2.0 });
    let request = parse_rerank_request(RerankProtocol::CohereV2, &body).unwrap();
    let model = listed_model("@cf/baai/bge-reranker-base", "Text Classification").await;
    let answer = Client::new()
        .ask::<ops::Rerank>(&cloudflare, model, request.clone())
        .await;
    let ranked = answer.unwrap().body.render(RerankProtocol::CohereV2, &request).unwrap();
    let ranked: Value = serde_json::from_str(&Json::from(ranked).stringify().unwrap()).unwrap();
    assert_eq!(
        ranked["results"],
        serde!([{ "index": 1, "relevance_score": 0.9 }, { "index": 0, "relevance_score": 0.1 }])
    );
    let sent = cloudflare.only();
    assert_eq!(sent.path(), "/run/@cf/baai/bge-reranker-base");
    assert_eq!(
        sent.json(),
        serde!({ "query": "Which?", "contexts": [{ "text": "one" }, { "text": "two" }], "top_k": 2 })
    );
}

#[tokio::test]
async fn decides() {
    let answers = serde!({ "spam": { "type": "noul", "noul": 0.9 } });
    let result = serde!({ "model": "clef", "answers": answers, "usage": { "input_tokens": 5, "output_tokens": 1 } });
    let cloudflare = Cloudflare::answering([serde!({ "result": result, "success": true })]);
    let question = json!({ "spam": json!({ "type": "noul", "instructions": "Is it spam?" }) });
    let body = json!({ "model": "m", "state": "Buy now", "questions": question });
    let request = parse_decision_request(DecisionProtocol::TypesafeSystemone, &body).unwrap();
    let model = listed_model("@cf/cloudflare/clef", "Text Generation").await;
    let answer = Client::new().ask::<ops::Decision>(&cloudflare, model, request).await;
    let answer = Json::from(answer.unwrap().body.raw).stringify().unwrap();
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["answers"], answers);
    let sent = cloudflare.only();
    assert_eq!(sent.path(), "/run/@cf/cloudflare/clef");
    assert_eq!(sent.json()["model"], "clef");
    assert_eq!(sent.json()["state"], "Buy now");
}

fn refusal(status: u16, code: u32, message: &str) -> (u16, &'static str, Bytes) {
    let body = serde!({ "success": false, "errors": [{ "code": code, "message": message }] });
    (status, "application/json", body.to_string().into())
}

#[tokio::test]
async fn is_switched_off_after_three_refusals_for_want_of_capacity() {
    let full = || refusal(429, 3040, "AiError: AiError: Service temporarily at capacity");
    let spent = || {
        refusal(
            429,
            3036,
            "AiError: you have used up your daily free allocation of 10,000 neurons.",
        )
    };
    let failed = || refusal(500, 3040, "AiError: Service temporarily at capacity");
    // With which versions, and what is answered to them.
    let switched_off = async |setting: Value, answers: Vec<(i64, (u16, &'static str, Bytes))>| {
        let switches = Arc::new(Switches::default());
        let mut client = Client::new();
        client.record = record(setting);
        client.repo = switches.clone();
        for (at, (version, answer)) in answers.into_iter().enumerate() {
            client.version = version;
            let cloudflare = Cloudflare::sending([answer]);
            // Whichever operation and model it is.
            if at % 2 == 0 {
                let request = json!({ "messages": json!([json!({ "role": "user", "content": "Hi" })]) });
                let model = UpstreamModel::listed("@cf/zai-org/glm-5.3");
                let _ = client
                    .ask::<ops::OpenAIChatCompletions>(&cloudflare, model, request)
                    .await;
            } else {
                let request = json!({ "input": "Hi" });
                let model = UpstreamModel::listed("@cf/baai/bge-m3");
                let _ = client.ask::<ops::OpenAIEmbeddings>(&cloudflare, model, request).await;
            }
        }
        std::mem::take(&mut *switches.0.lock())
    };
    let on = || serde!({ "disableAtCapacity": true });
    let once = vec![("up".to_owned(), 1)];

    assert_eq!(
        switched_off(on(), vec![(1, full()), (1, full()), (1, full())]).await,
        once
    );
    // What others say does not count, and does not answer anything either.
    let between = vec![(1, full()), (1, spent()), (1, full()), (1, failed()), (1, full())];
    assert_eq!(switched_off(on(), between).await, once);
    assert_eq!(
        switched_off(on(), vec![(1, spent()), (1, spent()), (1, spent())]).await,
        []
    );
    // An answer, or an edit, starts anew.
    let answered = vec![(1, full()), (1, full()), (1, chat()), (1, full()), (1, full())];
    assert_eq!(switched_off(on(), answered).await, []);
    let edited = vec![(1, full()), (1, full()), (2, full()), (2, full())];
    assert_eq!(switched_off(on(), edited).await, []);
    // Unless told to, never.
    for setting in [serde!({}), serde!({ "disableAtCapacity": false })] {
        assert_eq!(switched_off(setting, vec![(1, full()); 4]).await, []);
    }
}
