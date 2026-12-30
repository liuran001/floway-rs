//! What the upstream asks of the Gemini API and makes of its answers, which
//! have the shapes that the API gave on 2026-12-31.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::Result;
use bytes::Bytes;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse, RequestBody, ResponseBody, WebSocketDialer,
    read_replayable_body,
};
use floway_json::Json;
use floway_platform::FileStore;
use floway_protocols::decision::DecisionProtocol;
use floway_translate::decision::parse_decision_request;
use floway_upstream_aistudio::{AiStudioUpstream, KIND, check_has_models, validate_aistudio_manual_models};
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::ops::{self, OperationResult, ProtocolOp, UpstreamCall};
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_runtime::services::{MutateState, UpstreamHttp, UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::StreamExt as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::task::TaskTracker;

struct Idle;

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

    fn disable(&self, _: &str, _: i64) -> BoxFuture<'static, Result<bool>> {
        unreachable!()
    }

    fn save_state(&self, _: &str, _: MutateState) -> BoxFuture<'static, Result<()>> {
        unreachable!()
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

    fn path(&self) -> &str {
        let path = self
            .url
            .strip_prefix("https://generativelanguage.googleapis.com/v1beta");
        path.expect("a request to the Gemini API")
    }
}

/// Answers each request with the next answer, which has a type and a body.
#[derive(Default)]
struct Google {
    answers: Mutex<VecDeque<(u16, &'static str, Bytes)>>,
    sent: Mutex<Vec<Sent>>,
}

impl Google {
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

impl Fetcher for Google {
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

struct Http(Arc<Google>);

impl UpstreamHttp for Http {
    fn fetcher(&self, _: &UpstreamSnapshot) -> Arc<dyn Fetcher> {
        self.0.clone()
    }

    fn web_socket_dialer(&self, _: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer> {
        unreachable!()
    }
}
fn record() -> UpstreamRecord {
    UpstreamRecord {
        id: "up".to_owned(),
        name: "AI Studio".to_owned(),
        kind: KIND.to_owned(),
        enabled: true,
        usage_refresh_interval_minutes: 0,
        config: json!({ "apiKey": "a key" }),
        state: Value::Null,
        sort_order: 0,
        created_at: "2026-12-31T00:00:00.000Z".to_owned(),
        updated_at: "2026-12-31T00:00:00.000Z".to_owned(),
        option_overrides: Default::default(),
        disabled_public_model_ids: Vec::new(),
        proxy_fallback_list: Vec::new(),
        model_prefix: None,
        hue: 0,
    }
}

async fn ask<Op: ProtocolOp>(
    google: &Arc<Google>,
    model: UpstreamModel,
    request: Op::Request,
) -> OperationResult<Op::Response> {
    let files = tempfile::tempdir().unwrap();
    let upstream = AiStudioUpstream::default();
    let handler = Op::handler(upstream.pipelines()).expect("an operation of AI Studio");
    let call = UpstreamCall::<Op> {
        upstream: Arc::new(UpstreamSnapshot::new(&record(), 1)),
        model: Arc::new(model),
        headers: Arc::new(HttpHeaders::new()),
        request,
        services: UpstreamServices {
            http: Arc::new(Http(google.clone())),
            capture: None,
            repo: Arc::new(Idle),
            files: Arc::new(FileStore::open(files.path()).unwrap()),
            images: Arc::new(Idle),
            web_sockets: None,
            graceful_interrupt: None,
            responses_session: None,
            background: TaskTracker::new(),
        },
    };
    handler(call).await.outcome
}

fn floway(value: &Value) -> Json {
    floway_json::parse(&value.to_string()).unwrap()
}

fn plain(value: &Json) -> Value {
    serde_json::from_str(&value.stringify().unwrap()).unwrap()
}

async fn models(record: &UpstreamRecord, manual: Value, google: &Arc<Google>) -> Result<Vec<UpstreamModel>> {
    let manual = validate_aistudio_manual_models(Some(&manual)).unwrap();
    let access = UpstreamAccess {
        fetcher: google.clone(),
        repo: Arc::new(Idle),
    };
    AiStudioUpstream::default().get_models(record, &manual, access).await
}

fn listed(id: &str, methods: &[&str], thinks: bool) -> Value {
    let mut model = json!({
        "name": format!("models/{id}"),
        "displayName": format!("The {id}"),
        "inputTokenLimit": 1048576,
        "outputTokenLimit": 65536,
        "supportedGenerationMethods": methods,
    });
    if thinks {
        model["thinking"] = true.into();
    }
    model
}

const CHAT: [&str; 2] = ["generateContent", "countTokens"];

#[tokio::test]
async fn lists_what_floway_can_serve_with_what_the_listing_leaves_out() {
    let first = json!({
        "models": [
            listed("gemini-4-neon", &CHAT, true),
            listed("gemini-nano-banana-3", &CHAT, true),
            listed("gemini-3.8-flash-tts", &CHAT, false),
            listed("gemini-omni-1.2-flash", &CHAT, true),
            listed("lyria-4", &CHAT, true),
            listed("deep-research-preview-04-2026", &CHAT, true),
            listed("gemini-transcribe-1", &CHAT, false),
            listed("gemini-4-live", &["bidiGenerateContent"], true),
            json!({ "name": "models/genie-4", "displayName": "Genie 4" }),
        ],
        "nextPageToken": "a b",
    });
    let second = json!({
        "models": [
            listed("gemini-9-new", &CHAT, true),
            listed("gemini-stated", &CHAT, true),
            listed("gemini-embedding-2", &["embedContent"], false),
            listed("gemini-decision-2", &["createDecision"], false),
        ],
    });
    let google = Google::answering([first, second]);
    let manual = json!([{
        "upstreamModelId": "models/gemini-stated",
        "publicModelId": "mine",
        "endpoints": { "geminiGenerateContent": {} },
    }]);
    let models = models(&record(), manual, &google).await.unwrap();
    let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "mine",
            "gemini-4-neon",
            "gemini-nano-banana-3",
            "gemini-transcribe-1",
            "gemini-9-new",
            "gemini-embedding-2",
            "gemini-decision-2",
        ]
    );
    let shown = |id: &str| serde_json::to_value(models.iter().find(|model| model.id == id).unwrap()).unwrap();

    let neon = shown("gemini-4-neon");
    assert_eq!(neon["display_name"], "The gemini-4-neon");
    assert_eq!(neon["endpoints"], json!({ "geminiGenerateContent": {} }));
    let limits = json!({
        "max_output_tokens": 65536, "max_context_window_tokens": 1048576, "max_prompt_tokens": 1048576,
    });
    assert_eq!(neon["limits"], limits);
    let generation = json!({
        "modalities": { "input": ["text", "image", "audio"], "output": ["text"] },
        "reasoning": {
            "effort": { "supported": ["low", "medium", "high", "xhigh"], "default": "high" },
            "can_disable": false,
        },
    });
    assert_eq!(neon["generation"], generation);
    let rates = json!({
        "input_tokens": "0.000003", "input_cache_read_tokens": "0.00000015", "output_tokens": "0.000015",
    });
    assert_eq!(neon["pricing"]["entries"][0]["rates"], rates);

    let banana = shown("gemini-nano-banana-3");
    assert_eq!(banana["generation"]["modalities"]["output"], json!(["text", "image"]));
    let transcribe = shown("gemini-transcribe-1");
    assert_eq!(
        transcribe["generation"]["modalities"]["input"],
        json!(["text", "audio"])
    );
    let new = shown("gemini-9-new");
    assert_eq!(
        (&new["pricing"], &new["generation"]["reasoning"]),
        (&Value::Null, &json!({}))
    );
    let embedding = shown("gemini-embedding-2");
    assert_eq!(
        (&embedding["kind"], &embedding["generation"]),
        (&json!("embedding"), &Value::Null)
    );
    assert_eq!(embedding["limits"]["max_output_tokens"], Value::Null);
    let decision = shown("gemini-decision-2");
    assert_eq!(decision["decisionTarget"], json!({ "protocol": "gemini-decisions" }));

    let sent = google.sent.lock();
    let asked: Vec<_> = sent
        .iter()
        .map(|sent| (sent.path(), sent.header("x-goog-api-key")))
        .collect();
    let second = "/models?pageSize=1000&pageToken=a%20b";
    assert_eq!(
        asked,
        [("/models?pageSize=1000", Some("a key")), (second, Some("a key"))]
    );
}

#[tokio::test]
async fn lists_nothing_if_told_so() {
    let mut record = record();
    record.config = json!({ "apiKey": "a key", "modelsFetch": { "enabled": false } });
    let manual = json!([{ "upstreamModelId": "gemini-4-neon", "endpoints": { "geminiGenerateContent": {} } }]);
    let models = models(&record, manual, &Google::answering([])).await.unwrap();
    assert_eq!(models.len(), 1);
    assert!(check_has_models(&record.config, &[]).is_err());
    assert!(check_has_models(&json!({ "apiKey": "a key" }), &[]).is_ok());
}

#[test]
fn refuses_models_that_ai_studio_cannot_serve() {
    let is_valid = |model: Value| validate_aistudio_manual_models(Some(&json!([model]))).is_ok();
    let model = |endpoint: &str| json!({ "upstreamModelId": "m", "endpoints": { endpoint: {} } });
    assert!(is_valid(model("geminiGenerateContent")));
    assert!(is_valid(model("openaiChatCompletions")));
    assert!(!is_valid(model("anthropicMessages")));
    let embedding =
        |endpoint: &str| json!({ "upstreamModelId": "m", "kind": "embedding", "endpoints": { endpoint: {} } });
    assert!(is_valid(embedding("openaiEmbeddings")));
}

#[tokio::test]
async fn talks_by_the_methods_of_the_model() {
    let payload = json!({ "contents": [{ "role": "user", "parts": [{ "text": "Hi" }] }] });
    let event = json!({ "candidates": [{ "content": { "parts": [{ "text": "Hello" }] }, "finishReason": "STOP" }] });
    let google = Google::sending([(200, "text/event-stream", format!("data: {event}\n\n").into())]);
    let model = || UpstreamModel::listed("models/gemini-4-neon");
    let answer = ask::<ops::GeminiGenerateContent>(&google, model(), floway(&payload))
        .await
        .unwrap();
    let events: Vec<_> = answer.body.collect().await;
    assert_eq!(plain(events[0].as_ref().unwrap()), event);
    let sent = google.only();
    assert_eq!(sent.path(), "/models/gemini-4-neon:streamGenerateContent?alt=sse");
    assert_eq!(
        (sent.json(), sent.header("x-goog-api-key")),
        (payload.clone(), Some("a key"))
    );

    let google = Google::answering([json!({ "totalTokens": 8 })]);
    let count = ask::<ops::GeminiGenerateContentCountTokens>(&google, model(), floway(&payload))
        .await
        .unwrap();
    assert_eq!(plain(&count.body), json!({ "totalTokens": 8 }));
    let sent = google.only();
    let mut counted = payload;
    counted["model"] = "models/gemini-4-neon".into();
    assert_eq!(sent.path(), "/models/gemini-4-neon:countTokens");
    assert_eq!(sent.json(), json!({ "generateContentRequest": counted }));

    let done = "data: [DONE]\n\n";
    let google = Google::sending([(200, "text/event-stream", done.into())]);
    let payload = json!({ "model": "mine", "messages": [] });
    ask::<ops::OpenAIChatCompletions>(&google, model(), floway(&payload))
        .await
        .unwrap();
    let sent = google.only();
    assert_eq!(
        (sent.path(), sent.header("authorization")),
        ("/openai/chat/completions", Some("Bearer a key"))
    );
    assert_eq!(
        sent.json(),
        json!({ "model": "gemini-4-neon", "messages": [], "stream": true })
    );
}

#[tokio::test]
async fn embeds_in_batches_and_tells_the_tokens() {
    let answer = |count: usize, tokens: u32| {
        json!({
            "embeddings": vec![json!({ "values": [1.0, -0.5] }); count],
            "usageMetadata": { "promptTokenCount": tokens },
        })
    };
    let model = || UpstreamModel::listed("gemini-embedding-2");
    let google = Google::answering([answer(100, 290), answer(1, 3)]);
    let input: Vec<_> = (0..101).map(|index| index.to_string()).collect();
    let request = floway(&json!({ "model": "mine", "input": input, "dimensions": 2 }));
    let embedded = plain(
        &ask::<ops::OpenAIEmbeddings>(&google, model(), request)
            .await
            .unwrap()
            .body,
    );
    assert_eq!(embedded["data"].as_array().unwrap().len(), 101);
    assert_eq!(
        embedded["data"][100],
        json!({ "object": "embedding", "index": 100, "embedding": [1.0, -0.5] })
    );
    assert_eq!(embedded["usage"], json!({ "prompt_tokens": 293, "total_tokens": 293 }));
    let sent = std::mem::take(&mut *google.sent.lock());
    assert_eq!(sent[0].path(), "/models/gemini-embedding-2:batchEmbedContents");
    let last = json!({ "requests": [{
        "model": "models/gemini-embedding-2",
        "content": { "parts": [{ "text": "100" }] },
        "outputDimensionality": 2,
    }] });
    assert_eq!(sent[1].json(), last);

    // `gemini-embedding-001` does not tell what it took.
    let google = Google::answering([json!({ "embeddings": [{ "values": [1.0, -0.5] }] })]);
    let request = floway(&json!({ "input": "a text", "encoding_format": "base64" }));
    let embedded = plain(
        &ask::<ops::OpenAIEmbeddings>(&google, model(), request)
            .await
            .unwrap()
            .body,
    );
    assert_eq!(embedded["data"][0]["embedding"], "AACAPwAAAL8=");
    assert_eq!(embedded.get("usage"), None);
}

#[tokio::test]
async fn refuses_embeddings_it_has_no_words_for() {
    let model = || UpstreamModel::listed("gemini-embedding-2");
    let requests = [
        json!({ "input": [[1, 2]] }),
        json!({ "input": [] }),
        json!({}),
        json!({ "input": "a", "encoding_format": "int8" }),
    ];
    for request in requests {
        let google = Google::answering([]);
        match ask::<ops::OpenAIEmbeddings>(&google, model(), floway(&request)).await {
            Err(OperationError::Protocol { head, .. }) => assert_eq!(head.status, 400),
            _ => panic!("{request} was not refused"),
        }
    }
    // Too few vectors are no answer.
    let google = Google::answering([json!({ "embeddings": [] })]);
    let answer = ask::<ops::OpenAIEmbeddings>(&google, model(), floway(&json!({ "input": "a" }))).await;
    assert!(answer.is_err());
}

#[tokio::test]
async fn decides() {
    let google = Google::answering([json!({
        "answers": { "damaged": { "type": "noul", "noul": 0.99, "confidence": 0.99 } },
        "usage": { "total_input_tokens": 70, "total_output_tokens": 0, "total_tokens": 70 },
    })]);
    let request = json!({
        "model": "mine",
        "input": "The mug arrived cracked.",
        "questions": { "damaged": { "type": "noul", "instructions": "Damaged?" } },
    });
    let request = floway(&request);
    let request = parse_decision_request(DecisionProtocol::GeminiDecisions, &request).unwrap();
    let listing = Google::answering([json!({ "models": [listed("gemini-decision-2", &["createDecision"], false)] })]);
    let model = models(&record(), json!([]), &listing).await.unwrap().remove(0);
    let decided = ask::<ops::Decision>(&google, model, request).await.unwrap();
    assert_eq!(decided.body.usage.input_tokens, Some(70.0));
    let sent = google.only();
    assert_eq!(
        (sent.path(), sent.header("x-goog-api-key")),
        ("/decisions", Some("a key"))
    );
    assert_eq!(sent.json()["model"], "gemini-decision-2");
}
