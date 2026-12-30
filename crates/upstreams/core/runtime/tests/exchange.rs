//! Requests and responses against the TypeScript runtime:
//! `scripts/golden/upstream-exchange.mts`.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse, ReplayableBody, RequestBody, ResponseBody,
    WebSocketDialer, read_replayable_body,
};
use floway_json::{
    ExternalBlobRef, Json, LazyTextChunk, Text, decode_canonical_base64, encode_base64, encode_hex, parse, parse_as_js,
    string,
};
use floway_platform::{FileStore, sha256_hex};
use floway_protocols::common::{
    BufferedHttpBody, FileContent, HttpMultipartPart, HttpRequestBody, PartValue, UploadedFile,
};
use floway_protocols::openai_audio::TranscriptionRequest;
use floway_protocols::openai_images::ImagesEditsRequest;
use floway_protocols::{decision::DecisionProtocol, rerank::RerankProtocol};
use floway_translate::decision::parse_decision_request;
use floway_translate::rerank::parse_rerank_request;
use floway_upstream_runtime::body::serialize_request_body;
use floway_upstream_runtime::error::{OperationError, StreamFailure};
use floway_upstream_runtime::models_fetch::UpstreamModelsUnavailableError;
use floway_upstream_runtime::opaque_trailer as opaque;
use floway_upstream_runtime::ops::{self, EventStream, FramedEvent, OperationOk, ProtocolOp, Reply};
use floway_upstream_runtime::send::exchange;
use floway_upstream_runtime::services::{MutateState, UpstreamHttp, UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_runtime::{OutboundHttpRequest, UpstreamContractError};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::model::{DecisionTarget, RerankTarget, UpstreamModel};
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::StreamExt;

fn vectors() -> Json {
    match std::env::var("FLOWAY_EXCHANGE_VECTORS") {
        Ok(path) => parse(&std::fs::read_to_string(path).unwrap()).unwrap(),
        Err(_) => parse(include_str!("exchange.generated.json")).unwrap(),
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

fn unbase64(value: &str) -> Bytes {
    decode_canonical_base64(value).unwrap().into()
}

fn headers(value: &Json) -> HttpHeaders {
    list(value, "headers")
        .iter()
        .map(|line| {
            let line = line.as_array().unwrap();
            (line[0].as_str().unwrap(), line[1].as_str().unwrap())
        })
        .collect()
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

/// Answers once with what it holds.
struct Answer(Mutex<Option<HttpResponse>>);

impl Fetcher for Answer {
    fn fetch(&self, _: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        let response = self.0.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(response) })
    }
}

struct Reach(Arc<Answer>);

impl UpstreamHttp for Reach {
    fn fetcher(&self, _: &UpstreamSnapshot) -> Arc<dyn Fetcher> {
        self.0.clone()
    }

    fn web_socket_dialer(&self, _: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer> {
        unreachable!()
    }
}

fn response(case: &Json) -> HttpResponse {
    let mut map = http::HeaderMap::new();
    for (name, value) in headers(case).to_wire() {
        map.append(
            http::HeaderName::try_from(name).unwrap(),
            http::HeaderValue::try_from(string::trim(&value)).unwrap(),
        );
    }
    let body = match case.get("chunks").and_then(Json::as_array) {
        None => ResponseBody::empty(),
        Some(chunks) => {
            let mut chunks: Vec<Result<Bytes, HttpError>> = chunks
                .iter()
                .map(|chunk| Ok(unbase64(chunk.as_str().unwrap())))
                .collect();
            if case.get("breaks").and_then(Json::as_bool).unwrap() {
                chunks.push(Err(HttpError::Local("connection reset".into())));
            }
            ResponseBody::from_stream(Box::pin(futures_util::stream::iter(chunks)))
        }
    };
    HttpResponse {
        status: case.get("status").and_then(Json::as_index).unwrap() as u16,
        status_text: String::new(),
        headers: map,
        body,
    }
}

fn model(name: &str) -> UpstreamModel {
    let mut model: UpstreamModel = serde_json::from_value(serde_json::json!({
        "id": "m", "upstreamModelId": "m", "kind": "generation"
    }))
    .unwrap();
    if name != "bare" {
        model.rerank_target = Some(RerankTarget {
            protocol: RerankProtocol::CohereV2,
            path: None,
        });
        model.decision_target = Some(DecisionTarget {
            protocol: DecisionProtocol::TypesafeSystemone,
            path: None,
        });
    }
    model
}

fn json_text(value: &Json) -> Json {
    Json::text(value.stringify().unwrap())
}

fn buffered(body: &BufferedHttpBody) -> Json {
    match body {
        BufferedHttpBody::Json(value) => Json::object([("json", json_text(value))]),
        BufferedHttpBody::Text(text) => Json::object([("text", Json::from(text.as_str()))]),
        BufferedHttpBody::Bytes(bytes) => Json::object([("bytes", Json::text(encode_base64(bytes)))]),
        BufferedHttpBody::None => Json::object([("none", Json::Bool(true))]),
    }
}

/// How a response shows in the vectors.
trait Shown {
    async fn shown(self) -> Json;
}

async fn events<T>(mut stream: EventStream<T>, event: impl Fn(&T) -> &Json) -> Json {
    let (mut events, mut failed) = (Vec::new(), Json::Null);
    while let Some(item) = stream.next().await {
        match item {
            // The TypeScript decoder respells numbers, `1.0` as `1`.
            Ok(item) => {
                let text = event(&item).stringify().unwrap();
                events.push(Json::text(parse_as_js(&text).unwrap().to_string()));
            }
            Err(failure) => {
                if let StreamFailure::Protocol(_) = &failure {
                    assert!(stream.next().await.is_none());
                }
                failed = Json::object([("message", Json::text(failure.to_string()))]);
            }
        }
    }
    Json::object([("events", Json::array(events)), ("failed", failed)])
}

impl Shown for EventStream {
    async fn shown(self) -> Json {
        events(self, |event| event).await
    }
}

impl Shown for Json {
    async fn shown(self) -> Json {
        Json::object([("value", json_text(&self))])
    }
}

impl Shown for BufferedHttpBody {
    async fn shown(self) -> Json {
        Json::object([("body", buffered(&self))])
    }
}

impl<T: Shown> Shown for Reply<T> {
    async fn shown(self) -> Json {
        match self {
            Reply::Stream(stream) => stream.shown().await,
            Reply::Body(body) => body.shown().await,
        }
    }
}

impl<T: Shown> Shown for Reply<T, FramedEvent> {
    async fn shown(self) -> Json {
        match self {
            Reply::Stream(stream) => events(stream, |item| &item.event).await,
            Reply::Body(body) => body.shown().await,
        }
    }
}

impl Shown for floway_translate::rerank::RerankResponse {
    async fn shown(self) -> Json {
        Json::object([("parsed", json_text(&Json::from(self.raw)))])
    }
}

impl Shown for floway_translate::decision::DecisionResponse {
    async fn shown(self) -> Json {
        Json::object([("parsed", json_text(&Json::from(self.raw)))])
    }
}

fn error_shown(error: OperationError) -> Json {
    let failure = |error: &anyhow::Error| {
        let mut shown = vec![("message", Json::text(error.to_string()))];
        if let Some(contract) = error.downcast_ref::<UpstreamContractError>() {
            shown.push(("snippet", Json::text(contract.body_snippet.clone())));
        }
        Json::object(shown)
    };
    let (kind, value, head) = match error {
        OperationError::Protocol { head, error } => ("protocol", json_text(&error), Some(head)),
        OperationError::Raw { head, body } => ("raw", buffered(&body), Some(head)),
        OperationError::Transport { head, error } => ("transport", failure(&error), head),
        OperationError::Internal(error) => {
            return Json::object([("internal", Json::text(error.to_string()))]);
        }
    };
    let status = head.map_or(Json::Null, |head| Json::from(u64::from(head.status)));
    Json::object([(kind, value), ("status", status)])
}

async fn answer<Op: ProtocolOp>(case: &Json, files: Arc<FileStore>, request: Op::Request) -> Json
where
    Op::Response: Shown,
{
    let services = UpstreamServices {
        http: Arc::new(Reach(Arc::new(Answer(Mutex::new(Some(response(case))))))),
        capture: None,
        repo: Arc::new(NoRepo),
        files,
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: Default::default(),
    };
    let record: UpstreamRecord = serde_json::from_value(serde_json::json!({
        "id": "u", "kind": "custom", "name": "U", "enabled": true, "usageRefreshIntervalMinutes": 0, "sortOrder": 0,
        "createdAt": "", "updatedAt": "", "config": {}, "state": null, "optionOverrides": {},
        "disabledPublicModelIds": [], "proxyFallbackList": [], "modelPrefix": null, "hue": 0
    }))
    .unwrap();
    let outbound = OutboundHttpRequest {
        url: "https://upstream.test/".into(),
        method: "POST",
        headers: HttpHeaders::new(),
        body: HttpRequestBody::None,
    };
    let sent = exchange(&services, &UpstreamSnapshot::new(&record, 1), outbound).await;
    assert!(sent.dial_started_at.is_some());
    let decoded = match sent.outcome {
        Ok(response) => ops::decode_response::<Op>(&request, &model(str_of(case, "model")), response),
        Err(error) => Err(error),
    };
    match decoded {
        Ok(OperationOk { body, .. }) => body.shown().await,
        Err(error) => error_shown(error),
    }
}

#[tokio::test]
async fn responses_are_read_alike() {
    let directory = tempfile::tempdir().unwrap();
    let files = Arc::new(FileStore::open(directory.path()).unwrap());
    let vectors = vectors();
    for (at, case) in list(&vectors, "responses").iter().enumerate() {
        let payload = parse(str_of(case, "request")).unwrap();
        let files = files.clone();
        let anthropic = ops::MessagesRequest {
            payload: payload.clone(),
            anthropic_beta: Vec::new(),
        };
        let shown = match str_of(case, "op") {
            "openaiChatCompletions" => answer::<ops::OpenAIChatCompletions>(case, files, payload).await,
            "openaiResponses" => {
                let compact = case.get("compact").and_then(Json::as_bool).unwrap();
                let action = if compact {
                    ops::ResponsesAction::Compact
                } else {
                    ops::ResponsesAction::Generate
                };
                answer::<ops::OpenAIResponses>(case, files, ops::ResponsesRequest { payload, action }).await
            }
            "anthropicMessages" => answer::<ops::AnthropicMessages>(case, files, anthropic).await,
            "anthropicMessagesCountTokens" => answer::<ops::AnthropicMessagesCountTokens>(case, files, anthropic).await,
            "geminiGenerateContent" => answer::<ops::GeminiGenerateContent>(case, files, payload).await,
            "geminiGenerateContentCountTokens" => {
                answer::<ops::GeminiGenerateContentCountTokens>(case, files, payload).await
            }
            "openaiCompletions" => answer::<ops::OpenAICompletions>(case, files, payload).await,
            "openaiEmbeddings" => answer::<ops::OpenAIEmbeddings>(case, files, payload).await,
            "openaiImagesGenerations" => answer::<ops::OpenAIImagesGenerations>(case, files, payload).await,
            "openaiImagesEdits" => {
                let request = ImagesEditsRequest {
                    images: Vec::new(),
                    mask: None,
                    parameters: Default::default(),
                };
                answer::<ops::OpenAIImagesEdits>(case, files, request).await
            }
            "openaiAudioTranscriptions" => {
                let request = TranscriptionRequest { entries: Vec::new() };
                answer::<ops::OpenAIAudioTranscriptions>(case, files, request).await
            }
            "rerank" => {
                let request = parse(r#"{"model":"m","query":"q","documents":["d"]}"#).unwrap();
                let request = parse_rerank_request(RerankProtocol::CohereV2, &request).unwrap();
                answer::<ops::Rerank>(case, files, request).await
            }
            "decision" => {
                let request = r#"{"model":"m","state":"s","questions":{"q":{"type":"noul","question":"?"}}}"#;
                let request = parse(request).unwrap();
                match parse_decision_request(DecisionProtocol::TypesafeSystemone, &request) {
                    Ok(request) => answer::<ops::Decision>(case, files, request).await,
                    Err(error) => panic!("{error}"),
                }
            }
            "alphaSearch" => answer::<ops::AlphaSearch>(case, files, payload).await,
            op => panic!("{op}"),
        };
        let expected = case.get("result").unwrap();
        if expected
            .get("internal")
            .and_then(Json::as_str)
            .is_some_and(|error| error.starts_with("Cannot read"))
        {
            // TypeScript runs into a compaction without output.
            let message = shown
                .get("transport")
                .map(|error| str_of(error, "message"))
                .unwrap_or_default();
            assert!(message.contains("compaction without output"), "{shown:?}");
            continue;
        }
        assert_eq!(
            shown.stringify().unwrap(),
            expected.stringify().unwrap(),
            "response {at}: {}",
            str_of(case, "op"),
        );
    }
}

fn chunks(value: &Json) -> Text {
    Text::from_chunks(
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|chunk| match str_of(chunk, "kind") {
                "inline" => LazyTextChunk::Inline(str_of(chunk, "text").into()),
                _ => {
                    let blob = chunk.get("blob").unwrap().stringify().unwrap();
                    LazyTextChunk::Blob(Arc::new(serde_json::from_str::<ExternalBlobRef>(&blob).unwrap()))
                }
            }),
    )
}

/// `value` with the spilled texts it names.
fn revive(value: &Json, lazy: &Json) -> Json {
    match value {
        Json::Array(items) => Json::array(items.iter().map(|item| revive(item, lazy)).collect()),
        Json::Object(entries) => Json::object(entries.iter().map(|(key, entry)| (key.clone(), revive(entry, lazy)))),
        value => match value.as_str().and_then(|text| text.strip_prefix("@lazy:")) {
            Some(name) => Json::from(chunks(lazy.get(name).unwrap())),
            None => value.clone(),
        },
    }
}

fn part(entry: &Json, uploads: &Json) -> HttpMultipartPart {
    let entry = entry.as_array().unwrap();
    let value = match entry[1].as_str() {
        Some(text) => PartValue::Text(text.into()),
        None => {
            let file = uploads.get(str_of(&entry[1], "file")).unwrap();
            let content = match file.get("bytes") {
                Some(bytes) => FileContent::Bytes(unbase64(bytes.as_str().unwrap())),
                None => FileContent::LazyBase64 {
                    text: chunks(file.get("chunks").unwrap()),
                    byte_length: file.get("byteLength").and_then(Json::as_index).unwrap(),
                },
            };
            PartValue::File(UploadedFile {
                name: str_of(file, "name").into(),
                media_type: str_of(file, "mediaType").into(),
                content,
            })
        }
    };
    HttpMultipartPart {
        name: entry[0].as_str().unwrap().into(),
        value,
        content_type: None,
    }
}

#[tokio::test]
async fn bodies_are_sent_alike() {
    let vectors = vectors();
    let directory = tempfile::tempdir().unwrap();
    let files = Arc::new(FileStore::open(directory.path()).unwrap());
    for (key, bytes) in vectors.get("files").and_then(Json::as_object).unwrap() {
        files.put(key, &unbase64(bytes.as_str().unwrap())).await.unwrap();
    }
    let (lazy, uploads) = (vectors.get("lazy").unwrap(), vectors.get("uploads").unwrap());
    // The TypeScript boundary, as the generator fixes it.
    let fixed = encode_hex(
        &(0..16u8)
            .map(|at| at.wrapping_mul(17).wrapping_add(1))
            .collect::<Vec<_>>(),
    );
    for case in list(&vectors, "requests") {
        let body = case.get("body").unwrap();
        let input = if let Some(text) = body.get("text") {
            HttpRequestBody::Text(text.as_str().unwrap().into())
        } else if let Some(bytes) = body.get("bytes") {
            HttpRequestBody::Bytes {
                bytes: unbase64(bytes.as_str().unwrap()),
                media_type: body.get("mediaType").and_then(Json::as_str).map(str::to_owned),
            }
        } else if let Some(json) = body.get("json") {
            HttpRequestBody::Json(revive(&parse(json.as_str().unwrap()).unwrap(), lazy))
        } else if body.get("parts").is_some() {
            HttpRequestBody::Multipart(list(body, "parts").iter().map(|entry| part(entry, uploads)).collect())
        } else {
            HttpRequestBody::None
        };
        let mut lines = headers(case);
        let expected = case.get("result").unwrap();
        let sent = match serialize_request_body(input, &mut lines, &files) {
            Ok(sent) => sent,
            Err(error) => {
                assert_eq!(
                    Some(error.to_string().as_str()),
                    expected.get("error").and_then(Json::as_str)
                );
                continue;
            }
        };
        let boundary = lines
            .get("content-type")
            .and_then(|value| value.strip_prefix("multipart/form-data; boundary="))
            .map(str::to_owned);
        if boundary.is_some() {
            lines.set("content-type", format!("multipart/form-data; boundary={fixed}"));
        }
        assert_eq!(lines.to_wire(), headers(expected).to_wire(), "{body:?}");
        let Some(sent) = sent else {
            assert!(expected.get("contentLength").is_none());
            continue;
        };
        assert_eq!(
            expected.get("contentLength").and_then(Json::as_index),
            Some(sent.content_length()),
            "{body:?}"
        );
        let bytes = match &sent {
            RequestBody::Bytes(bytes) => Ok(bytes.clone()),
            RequestBody::Replayable(body) => {
                // Every dial opens the body anew.
                drop(body.open());
                read_replayable_body(body.as_ref() as &dyn ReplayableBody).await
            }
        };
        match bytes {
            Ok(bytes) => {
                let bytes = match &boundary {
                    None => bytes.to_vec(),
                    Some(boundary) => replace(&bytes, boundary.as_bytes(), fixed.as_bytes()),
                };
                let shown = if bytes.len() > 2000 {
                    sha256_hex(&bytes)
                } else {
                    encode_base64(&bytes)
                };
                assert_eq!(
                    expected.get("sent").and_then(Json::as_str),
                    Some(shown.as_str()),
                    "{body:?}"
                );
            }
            Err(error) => assert_eq!(
                expected.get("failed").and_then(Json::as_str),
                Some(error.to_string().as_str()),
                "{body:?}"
            ),
        }
    }
}

fn replace(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(from) {
            out.extend_from_slice(to);
            at += from.len();
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    out
}

#[test]
fn opaque_values_carry_trailers_alike() {
    for case in list(&vectors(), "opaques") {
        let value = str_of(case, "value");
        let trailer = unbase64(str_of(case, "trailer"));
        let decoded = opaque::decode_opaque_value(value);
        assert_eq!(decoded.origin.as_str(), str_of(case, "origin"), "{value}");
        assert_eq!(encode_base64(&decoded.bytes), str_of(case, "bytes"));
        assert_eq!(
            opaque::encode_opaque_value(&decoded.bytes, decoded.origin).unwrap(),
            str_of(case, "again")
        );
        assert_eq!(
            opaque::append_opaque_trailer(None, &trailer).unwrap(),
            str_of(case, "withoutOriginal")
        );
        assert_eq!(
            opaque::append_opaque_trailer(Some(&decoded), &trailer).unwrap(),
            str_of(case, "joined")
        );
        let split = |value: &str, minimum: usize| match opaque::split_opaque_trailer(value, minimum) {
            None => Json::Null,
            Some(split) => Json::array(vec![
                Json::text(encode_base64(split.original())),
                Json::text(encode_base64(split.trailer())),
            ]),
        };
        let minimum = case.get("minimum").and_then(Json::as_index).unwrap() as usize;
        assert_eq!(&split(str_of(case, "splitFrom"), minimum), case.get("split").unwrap());
        assert_eq!(&split(value, 1), case.get("splitValue").unwrap());
    }
}

#[test]
fn failed_listings_are_shown_alike() {
    for case in list(&vectors(), "displayed") {
        let headers = HttpHeaders::from_iter([("a", "2"), ("x-b", "1")]);
        let error = UpstreamModelsUnavailableError::answered(500, headers, str_of(case, "body").to_owned());
        let shown = parse(&serde_json::to_string(&error.display).unwrap()).unwrap();
        assert_eq!(&shown, case.get("shown").unwrap());
    }
}
