//! Upstreams of every vendor against the TypeScript packages, outside of
//! clients' requests: `scripts/golden/upstreams.mts`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use floway_gateway_app::vendors;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse, RequestBody, ResponseBody,
    read_replayable_body,
};
use floway_upstream_runtime::models_fetch::UpstreamModelsUnavailableError;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_runtime::services::{MutateState, UpstreamRuntimeRepo};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::model_config::models_field;
use floway_upstream_shared::record::UpstreamRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Vectors {
    facts: Value,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    at: i64,
    record: UpstreamRecord,
    next: UpstreamRecord,
    manual: Value,
    needs_network: Value,
    same: Value,
    projected: Value,
    models: Asked,
    scheduled: Option<Asked>,
}

/// What came of work that may ask the upstream.
#[derive(Deserialize)]
struct Asked {
    result: Value,
    exchanges: Vec<Turn>,
    /// What the upstream keeps afterwards.
    state: Value,
    metrics: Vec<Value>,
}

#[derive(Deserialize)]
struct Turn {
    sent: Value,
    answer: Answer,
}

#[derive(Deserialize)]
struct Answer {
    status: Option<u16>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    chunks: Vec<String>,
    fails: Option<String>,
}

/// The upstream and the state that is kept of it.
struct World {
    at: i64,
    answers: Mutex<VecDeque<Answer>>,
    sent: Mutex<Vec<Value>>,
    record: Mutex<UpstreamRecord>,
    metrics: Mutex<Vec<Value>>,
}

impl Fetcher for World {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let body = match request.body {
                None => Vec::new(),
                Some(RequestBody::Bytes(bytes)) => bytes.into(),
                Some(RequestBody::Replayable(body)) => read_replayable_body(&*body).await?.into(),
            };
            let mut headers = http::HeaderMap::new();
            for (name, value) in request.headers {
                headers.append(
                    http::HeaderName::try_from(name).unwrap(),
                    http::HeaderValue::try_from(value).unwrap(),
                );
            }
            self.sent.lock().unwrap().push(json!({
                "url": request.url,
                "method": request.method,
                "headers": HttpHeaders::from_response(&headers).to_wire(),
                "body": String::from_utf8(body).unwrap(),
            }));
            let answer = self.answers.lock().unwrap().pop_front();
            let answer = answer.expect("an answer to every request");
            if let Some(message) = answer.fails {
                return Err(HttpError::transport(message));
            }
            let mut headers = http::HeaderMap::new();
            for (name, value) in answer.headers {
                headers.append(
                    http::HeaderName::try_from(name).unwrap(),
                    http::HeaderValue::try_from(value).unwrap(),
                );
            }
            let chunks: Vec<_> = answer
                .chunks
                .into_iter()
                .map(|chunk| Ok(bytes::Bytes::from(chunk)))
                .collect();
            Ok(HttpResponse {
                status: answer.status.unwrap(),
                status_text: String::new(),
                headers,
                body: ResponseBody::from_stream(Box::pin(futures_util::stream::iter(chunks))),
            })
        })
    }
}

impl UpstreamRuntimeRepo for World {
    fn now_ms(&self) -> i64 {
        self.at
    }

    fn get_by_id(&self, id: &str) -> BoxFuture<'static, Result<Option<(UpstreamRecord, i64)>>> {
        let record = self.record.lock().unwrap().clone();
        let found = (record.id == id).then_some((record, 1));
        Box::pin(async move { Ok(found) })
    }

    fn disable(&self, _: &str, _: i64) -> BoxFuture<'static, Result<bool>> {
        unreachable!()
    }

    fn save_state(&self, _: &str, mut mutate: MutateState) -> BoxFuture<'static, Result<()>> {
        let mut record = self.record.lock().unwrap();
        let made = mutate(record.state.clone(), 1);
        let saved = made.map(|state| record.state = state);
        Box::pin(async move { saved })
    }

    fn record_metric(
        &self,
        _: &str,
        identity: UpstreamMetricIdentity,
        value: f64,
        timestamp: i64,
    ) -> BoxFuture<'static, Result<()>> {
        let metric = json!([identity.name, identity.labels, value, timestamp]);
        self.metrics.lock().unwrap().push(metric);
        Box::pin(async { Ok(()) })
    }
}

fn outcome(result: Result<impl Serialize>) -> Value {
    let error = match result {
        Ok(value) => return json!({ "ok": value }),
        Err(error) => error,
    };
    let mut shown = json!({ "error": error.to_string() });
    let refusal = error.downcast_ref::<UpstreamModelsUnavailableError>();
    if let Some(display) = refusal.and_then(|error| error.display.as_ref()) {
        shown["response"] = json!(display);
    }
    shown
}

/// Numbers are the same however they are written.
fn is_alike(ours: &Value, theirs: &Value) -> bool {
    match (ours, theirs) {
        (Value::Number(ours), Value::Number(theirs)) => ours.as_f64() == theirs.as_f64(),
        (Value::Array(ours), Value::Array(theirs)) => {
            ours.len() == theirs.len() && ours.iter().zip(theirs).all(|(ours, theirs)| is_alike(ours, theirs))
        }
        (Value::Object(ours), Value::Object(theirs)) => {
            let has = |(name, value): (&String, &Value)| ours.get(name).is_some_and(|own| is_alike(own, value));
            ours.len() == theirs.len() && theirs.iter().all(has)
        }
        _ => ours == theirs,
    }
}

struct Check {
    label: String,
    failures: usize,
}

impl Check {
    fn alike(&mut self, what: &str, ours: &Value, theirs: &Value) {
        if !is_alike(ours, theirs) {
            self.failures += 1;
            println!("=== {}: {what}\n- {theirs}\n+ {ours}", self.label);
        }
    }

    /// Does `work` where the upstream answers as it did, and compares what
    /// came of it.
    async fn asked<'w, T: Serialize, F>(
        &mut self,
        what: &str,
        world: &'w Arc<World>,
        asked: Asked,
        work: impl FnOnce(UpstreamAccess) -> F,
    ) where
        F: Future<Output = Result<T>> + 'w,
    {
        let (sent, answers): (Vec<_>, VecDeque<_>) =
            asked.exchanges.into_iter().map(|turn| (turn.sent, turn.answer)).unzip();
        *world.answers.lock().unwrap() = answers;
        let access = UpstreamAccess {
            fetcher: world.clone(),
            repo: world.clone(),
        };
        let result = outcome(work(access).await);
        self.alike(what, &unworded(result), &unworded(asked.result));
        let own = std::mem::take(&mut *world.sent.lock().unwrap());
        self.alike(
            &format!("{what}, sent"),
            &unnumbered(json!(own)),
            &unnumbered(json!(sent)),
        );
        let state = world.record.lock().unwrap().state.clone();
        self.alike(&format!("{what}, state"), &unworded(state), &unworded(asked.state));
        let metrics = std::mem::take(&mut *world.metrics.lock().unwrap());
        self.alike(&format!("{what}, metrics"), &json!(metrics), &json!(asked.metrics));
    }
}

/// Without the ids that every request, or every process, has of its own.
fn unnumbered(mut sent: Value) -> Value {
    for request in sent.as_array_mut().unwrap() {
        for header in request["headers"].as_array_mut().unwrap() {
            let is_id = matches!(
                header[0].as_str(),
                Some("editor-device-id" | "x-request-id" | "x-agent-task-id")
            );
            if is_id {
                assert_eq!(header[1].as_str().map(str::len), Some(36));
                header[1] = "an id".into();
            }
        }
    }
    sent
}

/// Without the wording of why a text is no JSON, which engines tell in their
/// own way and vendors tell or keep as the error of a probe.
fn unworded(state: Value) -> Value {
    match state {
        Value::String(text) if text.contains("JSON") || text.contains(" at line ") => "not JSON".into(),
        Value::Object(fields) => {
            let fields = fields.into_iter().map(|(name, value)| (name, unworded(value)));
            Value::Object(fields.collect())
        }
        other => other,
    }
}

async fn compare(upstream: &dyn Upstream, at: usize, case: Case) -> usize {
    let mut check = Check {
        label: format!("case {at}"),
        failures: 0,
    };
    let record = &case.record;
    let network = upstream.requires_network_for_models(&record.config);
    check.alike("needs the network", &outcome(network), &case.needs_network);
    let same = upstream.same_remote_connection(record, &case.next);
    check.alike("same connection", &outcome(same), &case.same);
    let manual = models_field(Some(&case.manual), "Custom").unwrap();
    let projected = upstream.project_manual_models(record, &manual);
    check.alike("manual models", &outcome(projected), &case.projected);
    let world = Arc::new(World {
        at: case.at,
        answers: Mutex::default(),
        sent: Mutex::default(),
        record: Mutex::new(record.clone()),
        metrics: Mutex::default(),
    });
    let work = |access| upstream.get_models(record, &manual, access);
    check.asked("models", &world, case.models, work).await;
    if let Some(scheduled) = case.scheduled {
        let record = world.record.lock().unwrap().clone();
        let work = |access| async {
            if let Some(task) = upstream.run_scheduled_task(&record, access) {
                task.await?;
            }
            Ok(Value::Null)
        };
        check.asked("scheduled task", &world, scheduled, work).await;
    }
    check.failures
}

async fn replay(vectors: &str) {
    let mut vectors: Vectors = serde_json::from_str(vectors).unwrap();
    if vectors.facts["kind"] == "cloudflare" {
        // This server also lists what Cloudflare hosts, once told to.
        vectors.facts["catalogMode"] = "hybrid".into();
    }
    let registry = vendors().runtime;
    let upstream = registry.get(vectors.facts["kind"].as_str().unwrap()).unwrap();
    let facts = json!({
        "kind": upstream.kind(),
        "catalogMode": upstream.catalog_mode(),
        "defaultOptions": upstream.default_options(),
    });
    assert_eq!(facts, vectors.facts);
    let mut failures = 0;
    for (at, case) in vectors.cases.into_iter().enumerate() {
        failures += compare(&**upstream, at, case).await;
    }
    assert_eq!(failures, 0);
}

#[tokio::test]
async fn custom() {
    replay(include_str!("custom.generated.json")).await;
}

#[tokio::test]
async fn azure() {
    replay(include_str!("azure.generated.json")).await;
}

#[tokio::test]
async fn cloudflare() {
    replay(include_str!("cloudflare.generated.json")).await;
}

#[tokio::test]
async fn ollama() {
    replay(include_str!("ollama.generated.json")).await;
}

#[tokio::test]
async fn vertex() {
    replay(include_str!("vertex.generated.json")).await;
}

#[tokio::test]
async fn kimi_code() {
    replay(include_str!("kimi-code.generated.json")).await;
}

#[tokio::test]
async fn chatgpt() {
    replay(include_str!("chatgpt.generated.json")).await;
}

/// Asking for a token again is waited for, but not here.
#[tokio::test(start_paused = true)]
async fn copilot() {
    replay(include_str!("copilot.generated.json")).await;
}

/// Vectors of another seed or size, for a check by hand.
#[tokio::test]
async fn others() {
    if let Ok(path) = std::env::var("FLOWAY_UPSTREAM_VECTORS") {
        replay(&std::fs::read_to_string(path).unwrap()).await;
    }
}
