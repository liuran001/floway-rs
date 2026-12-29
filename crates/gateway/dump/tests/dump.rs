//! Repeats the calls of `scripts/golden/dump.mts` and compares what is stored
//! and what the dashboard reads with the TypeScript implementation.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use bytes::Bytes;
use floway_gateway_contracts::dump::DumpTargetApi;
use floway_gateway_contracts::request_log::RequestLogOperation;
use floway_gateway_contracts::usage_metrics::{UsageMetricRecord, UsageQuantities};
use floway_gateway_dump::{
    CapturedResponse, DumpAccumulator, DumpBroker, DumpListOptions, DumpStore, Dumps, RequestLogConfig, RequestSnapshot,
};
use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_http::{BodyStream, HttpError, HttpHeaders, ReplayableBody, RequestBody};
use floway_json::Json;
use floway_platform::gzip::{gunzip_bytes, gzip_bytes};
use floway_platform::{FileStore, sha256_hex};
use floway_protocols::common::Frame;
use floway_upstream_runtime::http::{CapturedRequest, HttpCaptureRecorder, ResponseHead};
use futures_util::StreamExt as _;
use rusqlite::types::ValueRef;
use serde::Deserialize;
use serde_json::{Value, json};

struct Env(AtomicI64);

impl RepoEnv for Env {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }

    fn fill_random(&self, buf: &mut [u8]) {
        for (index, byte) in buf.iter_mut().enumerate() {
            *byte = (index * 17 + 1) as u8;
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Vectors {
    setup: Vec<String>,
    spill_threshold: usize,
    now: i64,
    requests: Vec<Request>,
    tables: Tables,
    queries: Vec<Query>,
    sweeps: Vec<Sweep>,
    after: Tables,
}

#[derive(Debug, PartialEq, Deserialize)]
struct Tables {
    records: Vec<Vec<Value>>,
    logs: Vec<Vec<Value>>,
    spilled: Vec<Vec<Value>>,
    blobs: Vec<Vec<Value>>,
}

impl Tables {
    /// Files are staged side by side, so their rows are in no order.
    fn sort(mut self) -> Self {
        for rows in [&mut self.spilled, &mut self.blobs] {
            rows.sort_by_key(|row| Value::from(row.clone()).to_string());
        }
        self
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    input: Input,
    steps: Vec<Step>,
    response: Option<Response>,
    responded_at: i64,
    published: Vec<Value>,
    files: Vec<(String, String)>,
    wire: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    key_id: String,
    at: i64,
    request: Snapshot,
    body: String,
    capture_payloads: bool,
    request_log: Option<LogConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body_byte_length: u64,
    stream_error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogConfig {
    user_id: i64,
    operation: String,
    runtime_location: String,
    client_ip: Option<String>,
}

#[derive(Deserialize)]
struct Step {
    step: String,
    at: i64,
    #[serde(default)]
    answer: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    raw_captured: bool,
    streamed: bool,
    bytes: String,
    payload_bytes: u64,
    stream_error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Query {
    key_id: String,
    options: Options,
    result: Vec<Value>,
}

#[derive(Deserialize)]
struct Options {
    before: Option<String>,
    q: Option<String>,
    failures: bool,
    limit: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sweep {
    key_id: String,
    now: i64,
    limit: i64,
    oldest: Option<i64>,
    deleted: i64,
}

fn vectors() -> Vectors {
    let text = match std::env::var("FLOWAY_DUMP_VECTORS") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("dump.generated.json").to_owned(),
    };
    serde_json::from_str(&text).unwrap()
}

fn decode(base64: &str) -> Bytes {
    floway_json::decode_canonical_base64(base64).unwrap().into()
}

fn brief(bytes: &[u8]) -> String {
    if bytes.len() > 3_000 {
        format!("{} {}", bytes.len(), sha256_hex(bytes))
    } else {
        floway_json::encode_base64(bytes)
    }
}

/// Ids are random: each stands for the request that got it.
#[derive(Default)]
struct Ids(Vec<(String, String)>);

impl Ids {
    fn text(&self, text: &str) -> String {
        self.0
            .iter()
            .fold(text.to_owned(), |text, (id, name)| text.replace(id, name))
    }

    /// `text` for the bytes of a file, which names the files of its bodies.
    fn bytes(&self, bytes: &[u8]) -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        for (id, name) in &self.0 {
            while let Some(at) = bytes.windows(id.len()).position(|part| part == id.as_bytes()) {
                bytes.splice(at..at + id.len(), name.bytes());
            }
        }
        bytes
    }

    fn value(&self, value: &Value) -> Value {
        serde_json::from_str(&self.text(&value.to_string())).unwrap()
    }

    fn id(&self, name: &str) -> String {
        let known = self.0.iter().find(|(_, known)| known == name);
        known.map_or_else(|| name.to_owned(), |(id, _)| id.clone())
    }
}

struct Fixture {
    repo: Repo,
    env: Arc<Env>,
    dumps: Dumps,
    files: tempfile::TempDir,
    ids: Ids,
}

impl Fixture {
    async fn new() -> Self {
        let Vectors {
            setup, spill_threshold, ..
        } = vectors();
        let db = SqlDatabase::open_in_memory().unwrap();
        let setup = setup.join(";");
        db.call(move |conn| {
            apply_migrations(conn, &MigrationSource::Embedded)?;
            Ok(conn.execute_batch(&setup)?)
        })
        .await
        .unwrap();
        let files = tempfile::tempdir().unwrap();
        let env = Arc::new(Env(AtomicI64::new(0)));
        let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), env.clone());
        let dumps = Dumps {
            store: DumpStore::new(repo.clone()).with_spill_threshold(spill_threshold),
            broker: DumpBroker::default(),
        };
        Self {
            repo,
            env,
            dumps,
            files,
            ids: Ids::default(),
        }
    }

    fn at(&self, now: i64) {
        self.env.0.store(now, Ordering::Relaxed);
    }

    async fn rows(&self, sql: &'static str) -> Vec<Vec<Value>> {
        let rows = self.repo.call(move |repo| {
            repo.all(sql, [], |row| {
                (0..row.column_count())
                    .map(|column| {
                        Ok(match row.get_ref(column)? {
                            ValueRef::Null => Value::Null,
                            ValueRef::Integer(value) => value.into(),
                            ValueRef::Real(value) => floway_json::js_number(value),
                            ValueRef::Text(text) => std::str::from_utf8(text).unwrap().into(),
                            ValueRef::Blob(_) => unreachable!(),
                        })
                    })
                    .collect()
            })
        });
        rows.await.unwrap()
    }

    async fn tables(&self) -> Tables {
        let named = |rows: Vec<Vec<Value>>| {
            rows.iter()
                .map(|row| row.iter().map(|value| self.ids.value(value)).collect())
                .collect()
        };
        Tables {
            records: named(self.rows("SELECT * FROM dump_records ORDER BY rowid").await),
            logs: named(self.rows("SELECT * FROM request_logs ORDER BY rowid").await),
            spilled: named(
                self.rows("SELECT file_key, owner_kind, owner_key, state, collect_after FROM spilled_files")
                    .await,
            ),
            blobs: named(self.rows("SELECT * FROM dump_record_blobs").await),
        }
        .sort()
    }

    async fn wire(&self, key_id: &str, id: &str) -> Option<String> {
        let stream = self
            .dumps
            .store
            .open_wire_stream(key_id.into(), id.into(), None)
            .await
            .unwrap()?;
        let chunks: Vec<_> = stream.map(Result::unwrap).collect().await;
        let text = String::from_utf8(chunks.concat()).unwrap();
        serde_json::from_str::<Value>(&text).unwrap();
        Some(self.ids.text(&text))
    }
}

impl Fixture {
    /// A request with this body whose key keeps dumps.
    fn accumulator(&self, body: Bytes) -> DumpAccumulator {
        let snapshot = RequestSnapshot {
            method: "POST".into(),
            path: "/v1/x".into(),
            headers: Vec::new(),
            body_length: body.len() as u64,
            stream_error: None,
        };
        let (repo, dumps) = (self.repo.clone(), Some(self.dumps.clone()));
        DumpAccumulator::new(repo, "kept".into(), snapshot, body, 0, dumps, None)
    }
}

/// Starts an exchange with an upstream.
fn send(dump: &DumpAccumulator, body: RequestBody) -> Box<dyn HttpCaptureRecorder> {
    dump.http_capture().unwrap().begin(CapturedRequest {
        upstream_id: "u1",
        url: "https://up.example",
        method: "POST",
        headers: &HttpHeaders::new(),
        body: Some(body),
    })
}

struct Chunks(Vec<Bytes>);

impl ReplayableBody for Chunks {
    fn content_length(&self) -> u64 {
        self.0.iter().map(|chunk| chunk.len() as u64).sum()
    }

    fn open(&self) -> BodyStream {
        futures_util::stream::iter(self.0.clone().into_iter().map(Ok)).boxed()
    }
}

fn lines(value: &Value) -> Vec<(String, String)> {
    serde_json::from_value(value.clone()).unwrap()
}

fn http_headers(value: &Value) -> HttpHeaders {
    let mut headers = HttpHeaders::new();
    for line in value.as_array().unwrap() {
        let text = |at: usize| line[at].as_str().unwrap();
        if line.get(2).is_some() {
            headers.set_secret(text(0), text(1));
        } else {
            headers.append(text(0), text(1));
        }
    }
    headers
}

/// The same frame, its event read as an upstream's is.
fn frame(step: &str) -> Frame {
    let step = floway_json::parse(step).unwrap();
    let frame = &step.as_array().unwrap()[1];
    match frame.get("type").and_then(Json::as_str) {
        Some("done") => Frame::Done,
        _ => Frame::Event(frame.get("event").unwrap().clone()),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Failure(String);

fn exchange(dump: &DumpAccumulator, exchange: &Value) {
    let Some(capture) = dump.http_capture() else {
        return;
    };
    let chunks = |value: &Value| -> Vec<Bytes> {
        let chunks = value.as_array().unwrap();
        chunks.iter().map(|chunk| decode(chunk.as_str().unwrap())).collect()
    };
    let headers = http_headers(&exchange["headers"]);
    let mut recorder = capture.begin(CapturedRequest {
        upstream_id: exchange["upstreamId"].as_str().unwrap(),
        url: exchange["url"].as_str().unwrap(),
        method: "POST",
        headers: &headers,
        body: match &exchange["body"] {
            Value::Null => None,
            Value::String(body) => Some(RequestBody::Bytes(decode(body))),
            body => Some(RequestBody::Replayable(Arc::new(Chunks(chunks(&body["stream"]))))),
        },
    });
    if let Some(status) = exchange["response"]["status"].as_u64() {
        recorder.response(&ResponseHead {
            status: status as u16,
            headers: http_headers(&exchange["response"]["headers"]),
        });
        for chunk in chunks(&exchange["response"]["chunks"]) {
            recorder.chunk(&chunk);
        }
    }
    match &exchange["end"] {
        Value::String(end) if end == "finish" => recorder.finish(),
        Value::String(end) if end == "none" => std::mem::forget(recorder),
        Value::String(_) => drop(recorder),
        end => recorder.fail(&Failure(end["fail"].as_str().unwrap().to_owned())),
    }
}

fn run(dump: &DumpAccumulator, text: &str) -> Value {
    let step: Vec<Value> = serde_json::from_str(text).unwrap();
    let string = |at: usize| step[at].as_str().unwrap();
    match string(0) {
        "requestedModel" => dump.requested_model(string(1)),
        "setUpstream" => dump.set_upstream(string(1)),
        "setTtftMs" => dump.set_ttft_ms(step[1].as_f64().unwrap()),
        "setTpotUs" => dump.set_tpot_us(step[1].as_f64().unwrap()),
        "setUpstreamRequestId" => dump.set_upstream_request_id(string(1)),
        "beginFailoverAttempt" => dump.begin_failover_attempt(),
        "markUpstreamAttemptError" => {
            let status = step[2].as_u64().map(|status| status as u16);
            dump.mark_upstream_attempt_error(string(1), status, step[3].as_str());
        }
        "consumeFailoverAttemptUpstreamError" => return json!(dump.take_attempt_upstream_error()),
        "error" if string(1) == "gateway" => dump.gateway_error(),
        "error" => dump.upstream_error(string(2)),
        "failed" if step[2] == true => dump.failed_with(string(1)),
        "failed" => dump.failed(string(1)),
        "frame" => dump.frame(&frame(text)),
        "upstreamFrame" => dump.upstream_frame(&frame(text)),
        "setUpstreamTargetApi" => {
            dump.set_upstream_target_api(serde_json::from_value::<DumpTargetApi>(step[1].clone()).unwrap());
        }
        "upstreamApiError" => {
            dump.upstream_api_error(400, lines(&step[1]["headers"]), step[1]["body"].as_str().map(decode))
        }
        "success" => {
            let quantities: Option<serde_json::Map<String, Value>> = serde_json::from_value(step[2].clone()).unwrap();
            let quantities: Option<UsageQuantities> = quantities.map(|quantities| {
                let entry = |(metric, quantity): (String, Value)| {
                    let metric = serde_json::from_value(metric.into()).unwrap();
                    (metric, quantity.as_str().unwrap().to_owned())
                };
                quantities.into_iter().map(entry).collect()
            });
            let text = |field: &str| step[1][field].as_str().unwrap();
            dump.success(text("model"), text("upstream"), quantities.as_ref())
                .unwrap();
        }
        "recordUsageDetail" => {
            let metrics: Vec<UsageMetricRecord> = serde_json::from_value(step[1].clone()).unwrap();
            let selector = serde_json::from_value(step[2].clone()).unwrap();
            let tier = step.get(3).map(|tier| tier.as_str().map(str::to_owned));
            dump.record_usage_detail(&metrics, &selector, tier).unwrap();
        }
        "exchange" => exchange(dump, &step[1]),
        other => panic!("unknown step {other}"),
    }
    Value::Null
}

fn operation(name: &str) -> RequestLogOperation {
    use RequestLogOperation::{Chat, CountTokens, Images};
    let known = [Chat, Images, CountTokens];
    known.into_iter().find(|known| known.as_str() == name).unwrap()
}

/// Makes the request again; what the dashboards were told of it.
async fn repeat(fixture: &Fixture, request: &Request) -> Vec<Value> {
    let Input {
        key_id, request_log, ..
    } = &request.input;
    let snapshot = &request.input.request;
    fixture.at(request.input.at);
    let mut channel = fixture.dumps.broker.subscribe(key_id);
    let dump = DumpAccumulator::new(
        fixture.repo.clone(),
        key_id.clone(),
        RequestSnapshot {
            method: snapshot.method.clone(),
            path: snapshot.path.clone(),
            headers: snapshot.headers.clone(),
            body_length: snapshot.body_byte_length,
            stream_error: snapshot.stream_error.clone(),
        },
        decode(&request.input.body),
        request.input.at,
        request.input.capture_payloads.then(|| fixture.dumps.clone()),
        request_log.as_ref().map(|config| RequestLogConfig {
            user_id: config.user_id,
            operation: operation(&config.operation),
            runtime_location: config.runtime_location.clone(),
            client_ip: config.client_ip.clone(),
        }),
    );
    for step in &request.steps {
        fixture.at(step.at);
        assert_eq!(run(&dump, &step.step), step.answer, "{}", step.step);
    }
    fixture.at(request.responded_at);
    match &request.response {
        None => dump.write_aborted().await.unwrap(),
        Some(response) => {
            let captured = CapturedResponse {
                status: response.status,
                headers: response.headers.clone(),
                raw_captured: response.raw_captured,
                streamed: response.streamed,
                bytes: decode(&response.bytes),
                payload_bytes: response.payload_bytes,
                stream_error: response.stream_error.clone(),
            };
            dump.write_captured(captured).await.unwrap();
        }
    }
    let mut published = Vec::new();
    while let Ok(metadata) = channel.try_recv() {
        published.push(json!([key_id, *metadata]));
    }
    published
}

/// The keys of the files under the root.
fn file_keys(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            found.push(path.strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/"));
        }
    }
    found
}

/// The files under the root that are not in `known`, by key.
fn new_files(root: &Path, known: &mut Vec<String>) -> Vec<(String, Vec<u8>)> {
    let mut keys = file_keys(root);
    keys.retain(|key| !known.contains(key));
    known.extend_from_slice(&keys);
    let read = |key: String| {
        let bytes = std::fs::read(root.join(&key)).unwrap();
        (key, gunzip_bytes(&bytes).unwrap())
    };
    keys.into_iter().map(read).collect()
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

#[tokio::test]
async fn records_what_typescript_records() {
    let vectors = vectors();
    let mut fixture = Fixture::new().await;
    let mut known = Vec::new();
    for (at, request) in vectors.requests.iter().enumerate() {
        let published = repeat(&fixture, request).await;
        let table = "SELECT id FROM dump_records UNION SELECT id FROM request_logs";
        for row in fixture.rows(table).await {
            let id = row[0].as_str().unwrap().to_owned();
            if fixture.ids.id(&id) == id && !fixture.ids.0.iter().any(|(known, _)| *known == id) {
                fixture.ids.0.push((id, format!("#{at}#")));
            }
        }
        let published: Vec<Value> = published.iter().map(|value| fixture.ids.value(value)).collect();
        assert_eq!(published, request.published, "request {at}");
        let files = new_files(fixture.files.path(), &mut known);
        let files = files
            .iter()
            .map(|(key, bytes)| (fixture.ids.text(key), brief(&fixture.ids.bytes(bytes))));
        assert_eq!(
            sorted(files.collect()),
            sorted(request.files.clone()),
            "files of request {at}"
        );
        let wire = fixture
            .wire(&request.input.key_id, &fixture.ids.id(&format!("#{at}#")))
            .await;
        if let Some(wire) = &wire
            && request
                .wire
                .as_ref()
                .is_none_or(|expected| brief(wire.as_bytes()) != *expected)
        {
            let expected = request.wire.as_deref().map(|text| {
                let bytes = floway_json::decode_canonical_base64(text);
                bytes.map_or_else(|| text.to_owned(), |bytes| String::from_utf8_lossy(&bytes).into_owned())
            });
            panic!("request {at}:\n{wire}\n{expected:?}");
        }
        assert_eq!(wire.is_some(), request.wire.is_some());
    }
    let tables = fixture.tables().await;
    let expected = vectors.tables.sort();
    assert!(!expected.blobs.is_empty());
    for (name, ours, theirs) in [
        ("records", &tables.records, &expected.records),
        ("logs", &tables.logs, &expected.logs),
        ("spilled", &tables.spilled, &expected.spilled),
        ("blobs", &tables.blobs, &expected.blobs),
    ] {
        assert_eq!(ours.len(), theirs.len(), "{name}");
        for (at, (ours, theirs)) in ours.iter().zip(theirs).enumerate() {
            assert_eq!(ours, theirs, "{name} {at}");
        }
    }

    fixture.at(vectors.now);
    for (at, query) in vectors.queries.iter().enumerate() {
        let options = DumpListOptions {
            before: query.options.before.as_deref().map(|name| fixture.ids.id(name)),
            query: query.options.q.clone(),
            failures: query.options.failures,
            limit: query.options.limit,
            seen_upstreams: None,
        };
        let list = fixture.dumps.store.list(query.key_id.clone(), options).await.unwrap();
        let list: Vec<Value> = list
            .iter()
            .map(|metadata| fixture.ids.value(&json!(metadata)))
            .collect();
        assert_eq!(list, query.result, "query {at}");
    }
    for sweep in &vectors.sweeps {
        let store = &fixture.dumps.store;
        let oldest = store.find_oldest_created_at(sweep.key_id.clone()).await.unwrap();
        assert_eq!(oldest, sweep.oldest);
        let deleted = store
            .delete_expired_batch(sweep.key_id.clone(), sweep.now, sweep.limit)
            .await;
        assert_eq!(deleted.unwrap(), sweep.deleted);
    }
    assert_eq!(fixture.tables().await, vectors.after.sort());
}

/// A key that keeps dumps, and a record written in the older form.
async fn with_record(files: &[(&str, &[u8])], columns: &str, values: &str) -> Fixture {
    let fixture = Fixture::new().await;
    for (key, bytes) in files {
        let bytes = gzip_bytes(bytes).unwrap();
        fixture.repo.files().put(key, &bytes).await.unwrap();
    }
    let staged = "INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after) VALUES \
         ('up', 'dump-response-upstream', json_array('kept', 'r'), 'staged', 1), \
         ('down', 'dump-response', json_array('kept', 'r'), 'staged', 1);";
    let metadata = r#"{"id":"r","startedAt":0,"completedAt":1,"method":"POST","path":"/v1/x","status":200,"model":null,"inputTokens":1.5,"outputTokens":null,"requestBytes":0,"responseBytes":0,"durationMs":1,"error":{"kind":"failed","reason":"\ud83d…"}}"#;
    let sql = format!(
        "{staged} INSERT INTO dump_records (key_id, id, created_at, meta_json, request_headers_json{columns}) \
         VALUES ('kept', 'r', 1, '{metadata}', '[]'{values})"
    );
    fixture
        .repo
        .call(move |repo| Ok(repo.conn.execute_batch(&sql)?))
        .await
        .unwrap();
    fixture
}

const META: &str = r#""meta":{"id":"r","startedAt":0,"completedAt":1,"method":"POST","path":"/v1/x","status":200,"model":null,"inputTokens":1.5,"outputTokens":null,"requestBytes":0,"responseBytes":0,"durationMs":1,"ttftMs":null,"error":{"kind":"failed","reason":"�…"},"targetApi":null,"upstream":null},"request":{"method":"POST","path":"/v1/x","headers":[],"body":{"encoding":"base64","data":""}},"response":{"status":200"#;

#[tokio::test]
async fn reads_records_of_older_forms() {
    let fixture = with_record(&[], "", "").await;
    assert_eq!(
        fixture.wire("kept", "r").await.unwrap(),
        format!(r#"{{{META},"headers":[],"body":{{"type":"none"}}}}}}"#)
    );
    let fixture = with_record(
        &[("up", b"[1]"), ("down", b"[2]")],
        ", response_headers_json, response_body_descriptor, response_upstream_body_descriptor",
        r#", '[["a","b"]]', '{"key":"down","type":"events"}', '{"key":"up","type":"bytes"}'"#,
    )
    .await;
    assert_eq!(
        fixture.wire("kept", "r").await.unwrap(),
        format!(
            r#"{{{META},"headers":[["a","b"]],"body":{{"type":"stream","events":[2]}},"upstream":{{"status":null,"headers":[],"body":{{"type":"bytes","body":{{"encoding":"base64","data":"WzFd"}}}}}}}}}}"#
        )
    );
    assert!(fixture.wire("off", "r").await.is_none());
    fixture.at(1 + 90_001);
    assert!(fixture.wire("kept", "r").await.is_none());
}

#[tokio::test]
async fn broken_captures_fail_before_or_in_the_stream() {
    let column = ", response_upstream_body_descriptor";
    let value = r#", '{"key":"up","type":"capture"}'"#;
    let open = async |files: &[(&str, &[u8])]| {
        let fixture = with_record(files, column, value).await;
        let store = &fixture.dumps.store;
        match store.open_wire_stream("kept".into(), "r".into(), None).await {
            Err(error) => Err(error.to_string()),
            Ok(stream) => {
                let mut end = None;
                let mut stream = stream.unwrap();
                while let Some(chunk) = stream.next().await {
                    assert!(end.is_none(), "nothing follows a failure");
                    end = chunk.err();
                }
                Ok(end.map(|error| error.to_string()))
            }
        }
    };
    let capture = |upstream: &str| {
        let body = r#"{"fileKey":"blob","encoding":"utf8"}"#;
        let answer = format!(r#"{{"body":{body},"complete":true,"error":null}}"#);
        format!(r#"{{"capture":{{"exchanges":[],"response":{answer}}}{upstream}}}"#).into_bytes()
    };
    let is_invalid = |opened: Result<Option<String>, String>| {
        opened.is_err_and(|error| error.starts_with("Invalid dump record r capture: "))
    };
    assert_eq!(open(&[]).await, Err("dump body missing for key=up".into()));
    assert!(is_invalid(open(&[("up", b"{}")]).await));
    assert!(is_invalid(open(&[("up", b"{\"capture\":")]).await));
    let bodiless = capture(r#","upstream":{"status":200,"headers":[],"body":{"type":"bytes"}}"#);
    assert!(is_invalid(open(&[("up", &bodiless)]).await));
    let capture = capture("");
    assert_eq!(open(&[("up", &capture), ("blob", b"12345")]).await, Ok(None));
    assert_eq!(
        open(&[("up", &capture)]).await,
        Ok(Some("dump body missing for key=blob".into()))
    );
    assert_eq!(
        open(&[("up", &capture), ("blob", b"\xff")]).await,
        Ok(Some("The encoded data was not valid for encoding utf-8".into()))
    );
}

/// The files of a record are closed once its reader leaves, whether or not it
/// has read anything: the task that holds them ends, which a runtime waits for
/// as it is dropped.
#[test]
fn a_reader_that_leaves_ends_the_rendering() {
    for pieces in [0, 1] {
        let (sender, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let body = vec![b'x'; 4 << 20];
                let column = ", response_headers_json, response_body_descriptor";
                let value = r#", '[]', '{"key":"down","type":"bytes"}'"#;
                let fixture = with_record(&[("down", &body)], column, value).await;
                let store = &fixture.dumps.store;
                let stream = store.open_wire_stream("kept".into(), "r".into(), None).await;
                let mut stream = stream.unwrap().unwrap();
                for _ in 0..pieces {
                    stream.next().await.unwrap().unwrap();
                }
            });
            drop(runtime);
            sender.send(()).unwrap();
        });
        let ended = ended.recv_timeout(std::time::Duration::from_secs(30));
        assert_eq!(ended, Ok(()), "after {pieces} pieces");
    }
}

#[tokio::test]
async fn upstreams_that_may_not_be_seen_are_left_out() {
    let body = |text: &str| json!({ "encoding": "utf8", "data": text });
    let request = |url: &str, text: &str| json!({ "url": url, "method": "POST", "headers": [], "body": body(text) });
    let answer = json!({ "status": 500, "headers": [], "body": body("cd"), "complete": true, "error": null });
    let blob = json!({ "fileKey": "blob", "encoding": "utf8" });
    let capture = json!({
        "capture": {
            "exchanges": [
                { "upstreamId": "u1", "request": request("https://one", "ab"), "response": answer, "error": null },
                { "upstreamId": "u2", "request": request("https://two", "ef"), "response": null, "error": "gone" },
            ],
            "response": { "body": blob, "complete": true, "error": null },
        },
        "upstream": { "status": 200, "headers": [], "body": { "type": "bytes", "body": body("jk") } },
    });
    let fixture = with_record(
        &[("up", capture.to_string().as_bytes()), ("blob", b"ghi")],
        ", upstream_id, response_upstream_body_descriptor",
        r#", 'u2', '{"key":"up","type":"capture"}'"#,
    )
    .await;
    let read = async |seen: Option<&[&str]>| {
        let seen = seen.map(|ids| ids.iter().map(|&id| id.to_owned()).collect());
        let store = &fixture.dumps.store;
        let stream = store.open_wire_stream("kept".into(), "r".into(), seen);
        let chunks: Vec<_> = stream.await.unwrap().unwrap().map(Result::unwrap).collect().await;
        let wire: Value = serde_json::from_slice(&chunks.concat()).unwrap();
        let exchanges = wire["capture"]["exchanges"].as_array().unwrap().iter();
        json!([
            exchanges
                .map(|exchange| json!([
                    exchange["upstreamId"],
                    exchange["request"]["body"]["data"],
                    exchange["response"]["body"]["data"],
                ]))
                .collect::<Vec<_>>(),
            wire["capture"]["response"]["body"]["data"],
            wire["meta"]["upstream"]["name"],
            wire["response"]["upstream"]["body"]["body"]["data"],
        ])
    };
    let (one, two) = (json!(["u1", "ab", "cd"]), json!(["u2", "ef", null]));
    assert_eq!(read(None).await, json!([[one, two], "ghi", "Second", "jk"]));
    assert_eq!(read(Some(&["u1"])).await, json!([[one], "ghi", null, null]));
    assert_eq!(read(Some(&["u2"])).await, json!([[two], "ghi", "Second", "jk"]));
    assert_eq!(read(Some(&[])).await, json!([[], "ghi", null, null]));
}

/// A request body of so many bytes in a file that is gone.
struct Unreadable(u64);

impl ReplayableBody for Unreadable {
    fn content_length(&self) -> u64 {
        self.0
    }

    fn open(&self) -> BodyStream {
        let gone = HttpError::Local("the file is gone".into());
        futures_util::stream::iter([Ok(Bytes::from_static(b"ab")), Err(gone)]).boxed()
    }
}

#[tokio::test]
async fn an_unreadable_request_body_costs_only_itself() {
    let fixture = Fixture::new().await;
    let dump = fixture.accumulator(Bytes::new());
    let gone = |length| RequestBody::Replayable(Arc::new(Unreadable(length)));
    for body in [gone(3), RequestBody::Bytes(Bytes::from_static(b"abc")), gone(1_000)] {
        send(&dump, body).finish();
    }
    dump.write_captured(CapturedResponse::default()).await.unwrap();
    let id = fixture.rows("SELECT id FROM dump_records").await[0][0].clone();
    let wire: Value = serde_json::from_str(&fixture.wire("kept", id.as_str().unwrap()).await.unwrap()).unwrap();
    let exchanges = &wire["capture"]["exchanges"];
    for unreadable in [&exchanges[0], &exchanges[2]] {
        assert_eq!(unreadable["request"]["body"]["data"], "");
        assert!(unreadable["error"].as_str().unwrap().contains("the file is gone"));
    }
    assert_eq!(exchanges[1]["request"]["body"]["data"], "YWJj");
    assert_eq!(exchanges[1]["error"], Value::Null);
    let tables = fixture.tables().await;
    assert_eq!(tables.spilled.len(), 1, "the capture");
    assert_eq!(file_keys(fixture.files.path()).len(), 1);
}

/// A request that nobody waits for any more leaves no files, though bodies of
/// it are on their way into some.
#[tokio::test]
async fn an_aborted_request_leaves_no_files() {
    let fixture = Fixture::new().await;
    let large = Bytes::from(vec![b'x'; 200_000]);
    let dump = fixture.accumulator(large.clone());
    let mut recorder = send(&dump, RequestBody::Bytes(large.clone()));
    recorder.response(&ResponseHead {
        status: 200,
        headers: HttpHeaders::new(),
    });
    recorder.chunk(&large);
    recorder.chunk(&large);
    dump.write_aborted().await.unwrap();
    recorder.chunk(&large);
    recorder.finish();
    assert!(fixture.tables().await.spilled.is_empty());
    assert!(file_keys(fixture.files.path()).is_empty());
}

/// The view of a translated turn shares the blob of the answer it is of.
#[tokio::test]
async fn large_bodies_are_stored_once() {
    let fixture = Fixture::new().await;
    let dump = fixture.accumulator(Bytes::from(vec![b'x'; 1_000]));
    dump.set_upstream_target_api(DumpTargetApi::OpenAIResponses);
    let mut recorder = send(&dump, RequestBody::Bytes(Bytes::new()));
    recorder.response(&ResponseHead {
        status: 200,
        headers: http_headers(&json!([["content-type", "text/plain"]])),
    });
    let answer = "é".repeat(100_000);
    for chunk in answer.as_bytes().chunks(7_001) {
        recorder.chunk(&Bytes::copy_from_slice(chunk));
    }
    recorder.finish();
    dump.write_captured(CapturedResponse::default()).await.unwrap();
    let tables = fixture.tables().await;
    assert_eq!(tables.blobs.len(), 1);
    let kinds: Vec<&Value> = tables.spilled.iter().map(|row| &row[1]).collect();
    assert_eq!(
        sorted(kinds.iter().map(|kind| kind.as_str().unwrap()).collect()),
        ["dump-blob", "dump-request", "dump-response-upstream",]
    );
    assert!(tables.spilled.iter().all(|row| row[3] == "owned"));
    let id = fixture.rows("SELECT id FROM dump_records").await[0][0].clone();
    let wire: Value = serde_json::from_str(&fixture.wire("kept", id.as_str().unwrap()).await.unwrap()).unwrap();
    let body = json!({ "encoding": "utf8", "data": answer });
    assert_eq!(wire["capture"]["exchanges"][0]["response"]["body"], body);
    assert_eq!(
        wire["response"]["upstream"]["body"],
        json!({ "type": "bytes", "body": body })
    );
    assert_eq!(wire["request"]["body"]["encoding"], "base64");
}

#[tokio::test]
async fn channels_end_when_dumps_are_turned_off() {
    let fixture = with_record(&[], "", "").await;
    let broker = &fixture.dumps.broker;
    let metadata = fixture.dumps.store.list(
        "kept".into(),
        DumpListOptions {
            limit: 1,
            ..Default::default()
        },
    );
    let metadata = metadata.await.unwrap().remove(0);
    let (mut first, mut second) = (broker.subscribe("kept"), broker.subscribe("kept"));
    let mut other = broker.subscribe("off");
    broker.publish("kept", metadata.clone());
    drop(second.recv().await.unwrap());
    broker.close("kept");
    assert_eq!(*first.recv().await.unwrap(), metadata);
    assert!(first.recv().await.is_none() && second.recv().await.is_none());
    broker.publish("kept", metadata);
    assert!(other.try_recv().is_err());
}
