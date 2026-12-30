//! What a capture sees of an exchange, and how failures are told apart.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse, RequestBody, ResponseBody, WebSocketDialer,
};
use floway_json::parse;
use floway_platform::FileStore;
use floway_protocols::common::HttpRequestBody;
use floway_upstream_runtime::http::{CapturedRequest, HttpCapture, HttpCaptureRecorder};
use floway_upstream_runtime::send::{Exchange, RawResponse, send_http};
use floway_upstream_runtime::services::{MutateState, UpstreamHttp, UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_runtime::{OperationError, OutboundHttpRequest, ResponseHead};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::StreamExt;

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

type Log = Arc<Mutex<Vec<String>>>;

struct Capture(Log);

struct Recorder {
    log: Log,
    ended: bool,
}

impl HttpCapture for Capture {
    fn begin(&self, request: CapturedRequest<'_>) -> Box<dyn HttpCaptureRecorder> {
        let body = match &request.body {
            Some(RequestBody::Bytes(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
            _ => String::new(),
        };
        let line = format!(
            "{} {} {} {:?} {body}",
            request.upstream_id, request.method, request.url, request.headers
        );
        self.0.lock().unwrap().push(line);
        Box::new(Recorder {
            log: self.0.clone(),
            ended: false,
        })
    }
}

impl Recorder {
    fn log(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }
}

impl HttpCaptureRecorder for Recorder {
    fn response(&mut self, head: &ResponseHead) {
        self.log(format!("head {}", head.status));
    }
    fn chunk(&mut self, chunk: &Bytes) {
        self.log(format!("chunk {}", String::from_utf8_lossy(chunk)));
    }
    fn finish(mut self: Box<Self>) {
        self.ended = true;
        self.log("finish".into());
    }
    fn fail(mut self: Box<Self>, error: &(dyn std::error::Error + 'static)) {
        self.ended = true;
        self.log(format!("fail {error}"));
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if !self.ended {
            self.log("cancel".into());
        }
    }
}

type Answer = fn() -> Option<Result<HttpResponse, HttpError>>;

struct Fake(Answer, Arc<Mutex<Option<FetchRequest>>>);

impl Fetcher for Fake {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        *self.1.lock().unwrap() = Some(request);
        let answer = self.0();
        Box::pin(async move {
            match answer {
                Some(answer) => answer,
                None => std::future::pending().await,
            }
        })
    }
}

struct Reach(Arc<Fake>);

impl UpstreamHttp for Reach {
    fn fetcher(&self, _: &UpstreamSnapshot) -> Arc<dyn Fetcher> {
        self.0.clone()
    }

    fn web_socket_dialer(&self, _: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer> {
        unreachable!()
    }
}

struct Setup {
    services: UpstreamServices,
    upstream: UpstreamSnapshot,
    log: Log,
    fetched: Arc<Mutex<Option<FetchRequest>>>,
    _directory: tempfile::TempDir,
}

fn setup(answer: Answer) -> Setup {
    let directory = tempfile::tempdir().unwrap();
    let (log, fetched) = (Log::default(), Arc::default());
    let record: UpstreamRecord = serde_json::from_value(serde_json::json!({
        "id": "u", "kind": "custom", "name": "U", "enabled": true, "usageRefreshIntervalMinutes": 0, "sortOrder": 0,
        "createdAt": "", "updatedAt": "", "config": {}, "state": null, "optionOverrides": {},
        "disabledPublicModelIds": [], "proxyFallbackList": [], "modelPrefix": null, "hue": 0
    }))
    .unwrap();
    Setup {
        services: UpstreamServices {
            http: Arc::new(Reach(Arc::new(Fake(answer, Arc::clone(&fetched))))),
            capture: Some(Arc::new(Capture(log.clone()))),
            repo: Arc::new(NoRepo),
            files: Arc::new(FileStore::open(directory.path()).unwrap()),
            images: Arc::new(NoImages),
            web_sockets: None,
            graceful_interrupt: None,
            responses_session: None,
            background: Default::default(),
        },
        upstream: UpstreamSnapshot::new(&record, 1),
        log,
        fetched,
        _directory: directory,
    }
}

impl Setup {
    async fn send(&self) -> Exchange {
        let mut headers = HttpHeaders::new();
        headers.set_secret("authorization", "Bearer key");
        let request = OutboundHttpRequest {
            url: "https://up.test/".into(),
            method: "POST",
            headers,
            body: HttpRequestBody::Json(parse(r#"{"a":1}"#).unwrap()),
        };
        send_http(&self.services, &self.upstream, request).await
    }

    /// What the capture saw after the request itself.
    fn seen(&self) -> Vec<String> {
        self.log.lock().unwrap()[1..].to_vec()
    }
}

fn respond(body: ResponseBody) -> Option<Result<HttpResponse, HttpError>> {
    Some(Ok(HttpResponse {
        status: 200,
        status_text: String::new(),
        headers: http::HeaderMap::new(),
        body,
    }))
}

fn chunks(items: Vec<Result<Bytes, HttpError>>) -> ResponseBody {
    ResponseBody::from_stream(Box::pin(futures_util::stream::iter(items)))
}

fn body(exchange: Exchange) -> ResponseBody {
    let RawResponse { head, body, .. } = exchange.outcome.unwrap();
    assert_eq!(head.status, 200);
    body
}

#[tokio::test]
async fn a_capture_sees_the_exchange_without_credentials() {
    let setup = setup(|| respond(chunks(vec![Ok("a".into()), Ok("b".into())])));
    let sent = setup.send().await;
    assert!(sent.dial_started_at.is_some());
    assert_eq!(body(sent).collect().await.unwrap(), "ab");
    assert_eq!(
        *setup.log.lock().unwrap(),
        [
            r#"u POST https://up.test/ [authorization: [redacted], content-type: application/json] {"a":1}"#,
            "head 200",
            "chunk a",
            "chunk b",
            "finish"
        ]
    );
    let fetched = setup.fetched.lock().unwrap().take().unwrap();
    assert_eq!(fetched.headers[0], ("authorization".into(), "Bearer key".into()));
}

#[tokio::test]
async fn a_response_without_a_body_finishes_at_once() {
    let setup = setup(|| respond(ResponseBody::empty()));
    let _body = body(setup.send().await);
    assert_eq!(setup.seen(), ["head 200", "finish"]);
}

#[tokio::test]
async fn leaving_a_response_cancels_it() {
    let setup = setup(|| respond(chunks(vec![Ok("a".into()), Ok("b".into())])));
    let mut stream = body(setup.send().await).into_stream();
    stream.next().await.unwrap().unwrap();
    drop(stream);
    assert_eq!(setup.seen(), ["head 200", "chunk a", "cancel"]);
}

#[tokio::test]
async fn leaving_before_the_response_cancels_the_request() {
    let setup = setup(|| None);
    {
        let sending = std::pin::pin!(setup.send());
        assert!(futures_util::poll!(sending).is_pending());
    }
    assert_eq!(setup.seen(), ["cancel"]);
}

#[tokio::test]
async fn a_body_that_breaks_fails_the_exchange() {
    let setup = setup(|| respond(chunks(vec![Ok("a".into()), Err(HttpError::transport("reset"))])));
    body(setup.send().await).collect().await.unwrap_err();
    assert_eq!(setup.seen(), ["head 200", "chunk a", "fail reset"]);
}

#[tokio::test]
async fn only_failures_of_the_network_are_the_upstreams() {
    let network = setup(|| Some(Err(HttpError::transport("refused"))));
    let sent = network.send().await;
    assert!(sent.dial_started_at.is_some());
    assert!(matches!(
        sent.outcome,
        Err(OperationError::Transport { head: None, .. })
    ));
    assert_eq!(network.seen(), ["fail refused"]);

    // The body's own failure counts, also inside the dial's.
    let source = setup(|| {
        Some(Err(HttpError::Aggregate {
            message: "all failed".into(),
            errors: vec![
                HttpError::transport("refused"),
                HttpError::BodySource {
                    message: "blob gone".into(),
                    source: None,
                },
            ],
        }))
    });
    assert!(matches!(source.send().await.outcome, Err(OperationError::Internal(_))));
    assert_eq!(source.seen(), ["fail blob gone"]);
}
