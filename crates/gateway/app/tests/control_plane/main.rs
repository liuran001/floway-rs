//! Repeats the requests of `scripts/golden/control-plane.mts` and compares
//! what the dashboard gets, what others are sent and which rows change with the
//! TypeScript implementation.

mod aistudio;
mod cloudflare;
mod delegation;
mod hidden_upstreams;
mod invitation_codes;
mod leaderboard;
mod model_availability;
mod trials;
mod upstream_groups;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use bytes::Bytes;
use floway_gateway_app::{Gateway, vendors};
use floway_gateway_contracts::dump::{DumpMetadata, DumpUpstreamRef};
use floway_gateway_data_plane::{CodexCatalogs, Environment};
use floway_gateway_dial::{DialEnvironment, ProxyEntry, Transport};
use floway_gateway_dump::{DumpBroker, DumpStore, Dumps};
use floway_gateway_repo::{Ctx, MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_gateway_runtime::{Auth, CachedImageProcessor};
use floway_http::{
    BoxFuture, DialStage, FetchRequest, Fetcher, HttpError, HttpRequest, HttpResponse, RequestBody, ResponseBody,
    WebSocketConnection, read_replayable_body,
};
use floway_platform::{Env, FileStore};
use floway_proxy::{ProxyRequestTarget, WebSocketRequest};
use regress::Regex;
use rusqlite::types::{Value as SqlValue, ValueRef};
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt as _;

#[derive(Deserialize)]
struct Vectors {
    setup: Vec<String>,
    /// What is in the file store.
    #[serde(default)]
    files: BTreeMap<String, String>,
    tables: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    at: i64,
    drawn: u32,
    #[serde(default)]
    reset: bool,
    env: BTreeMap<String, String>,
    request: Request,
    /// What is recorded for API keys while the response is open, which ends it.
    #[serde(default)]
    published: BTreeMap<String, Vec<Value>>,
    exchanges: Vec<Exchange>,
    response: Response,
    /// Tables with the rows that went and those that came.
    changes: Vec<(String, Vec<String>, Vec<String>)>,
}

#[derive(Deserialize)]
struct Request {
    path: String,
    method: String,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Deserialize)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
struct Sent {
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Answer {
    status: Option<u16>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    body: Option<String>,
    fails: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Exchange {
    sent: Sent,
    answer: Answer,
}

/// The clock and the randomness of the vectors.
#[derive(Default)]
struct World {
    now: AtomicI64,
    drawn: AtomicU32,
}

impl RepoEnv for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::Relaxed)
    }

    fn fill_random(&self, bytes: &mut [u8]) {
        let drawn = self.drawn.fetch_add(1, Ordering::Relaxed) + 1;
        let mixed = drawn.wrapping_mul(0x9e37_79b1);
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = ((mixed >> ((index & 3) * 8)) as u8).wrapping_add((index * 17) as u8);
        }
    }
}

/// Everything outside of the server.
#[derive(Clone, Default)]
struct Outside {
    script: Arc<Mutex<VecDeque<Exchange>>>,
    differences: Arc<Mutex<Vec<String>>>,
    /// Answers only when as many requests are waiting.
    together: Option<Arc<tokio::sync::Barrier>>,
}

/// As iterating over `Headers` lists them.
fn header_lines(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut lines = BTreeMap::<String, String>::new();
    for (name, value) in headers {
        lines
            .entry(name.to_ascii_lowercase())
            .and_modify(|known| *known += &format!(", {value}"))
            .or_insert_with(|| value.trim().to_owned());
    }
    lines.into_iter().collect()
}

/// Random ids as they are, whichever they are.
fn without_uuids(headers: &[(String, String)]) -> Vec<(String, String)> {
    static UUID: LazyLock<Regex> = LazyLock::new(|| Regex::new("[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}").unwrap());
    let masked = |value: &String| UUID.replace_all(value, "uuid");
    headers
        .iter()
        .map(|(name, value)| (name.clone(), masked(value)))
        .collect()
}

impl Outside {
    /// The attempt to reach `address`, of which the vectors do not know what it
    /// was for.
    fn take_refused(&self, address: &str) -> Option<Exchange> {
        let mut script = self.script.lock().unwrap();
        let at = script.iter().position(|known| known.sent.url == address)?;
        script.remove(at)
    }

    /// Goes over a connection of its own to `through`, which the vectors see
    /// the bytes of.
    fn tunnelled(
        &self,
        through: String,
        target: &ProxyRequestTarget,
        request: &HttpRequest,
    ) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        if self.take_refused(&through).is_some() {
            let message = format!("tcp connect to {through} failed");
            return Box::pin(async { Err(HttpError::dial(DialStage::TcpConnect, message, None)) });
        }
        let scheme = if target.tls { "https" } else { "http" };
        let request = FetchRequest {
            url: format!(
                "{through} -> {scheme}://{}:{}{}",
                target.host, target.port, request.path
            ),
            method: request.method.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
        };
        Box::pin(async {
            let mut response = self.answer(request).await?;
            let body = response.body.collect().await?;
            response.headers.append("content-length", body.len().into());
            response.body = ResponseBody::from_stream(Box::pin(futures_util::stream::iter([Ok(body)])));
            Ok(response)
        })
    }

    async fn answer(&self, request: FetchRequest) -> Result<HttpResponse, HttpError> {
        let body = match request.body {
            None => Bytes::new(),
            Some(RequestBody::Bytes(bytes)) => bytes,
            Some(RequestBody::Replayable(body)) => read_replayable_body(&*body).await?,
        };
        let sent = Sent {
            url: request.url,
            method: request.method,
            headers: header_lines(&request.headers),
            body: String::from_utf8_lossy(&body).into_owned(),
        };
        if let Some(together) = &self.together {
            together.wait().await;
        }
        let expected = {
            let mut script = self.script.lock().unwrap();
            let is_alike = |known: &Exchange| known.sent.url == sent.url && known.sent.method == sent.method;
            let same = script.iter().position(|known| known.sent == sent);
            let at = same.or_else(|| script.iter().position(is_alike));
            at.and_then(|at| script.remove(at))
        };
        let Some(Exchange { sent: known, answer }) = expected else {
            let mut differences = self.differences.lock().unwrap();
            differences.push(format!("nobody else is sent {sent:?}"));
            return Err(HttpError::transport("no answer to this request"));
        };
        let is_alike = known.body == sent.body && without_uuids(&known.headers) == without_uuids(&sent.headers);
        if !is_alike {
            let mut differences = self.differences.lock().unwrap();
            differences.push(format!("sent\n  - {known:?}\n  + {sent:?}"));
        }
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
        let chunks: Vec<_> = answer.body.into_iter().map(|body| Ok(Bytes::from(body))).collect();
        Ok(HttpResponse {
            status: answer.status.unwrap_or(200),
            status_text: String::new(),
            headers,
            body: ResponseBody::from_stream(Box::pin(futures_util::stream::iter(chunks))),
        })
    }
}

impl Fetcher for Outside {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(self.answer(request))
    }
}

impl Transport for Outside {
    fn direct_fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(self.answer(request))
    }

    fn direct_connect<'a>(
        &'a self,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        self.tunnelled(format!("{}:{}", target.host, target.port), target, request)
    }

    fn proxied<'a>(
        &'a self,
        proxy: &'a ProxyEntry,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        self.tunnelled(
            format!("{}:{}", proxy.config.host(), proxy.config.port()),
            target,
            request,
        )
    }

    fn web_socket<'a>(
        &'a self,
        _: Option<&'a ProxyEntry>,
        _: &'a ProxyRequestTarget,
        _: &'a WebSocketRequest,
    ) -> BoxFuture<'a, Result<WebSocketConnection, HttpError>> {
        unreachable!()
    }
}
/// Some times are told by the clock of SQLite, which is that of the computer.
fn is_now(text: &str) -> bool {
    let is_time = |at, byte: u8| match at {
        4 | 7 => byte == b'-',
        10 => byte == b'T' || byte == b' ',
        _ => byte.is_ascii_digit() || b":.Z".contains(&byte),
    };
    let mut bytes = text.bytes().enumerate();
    (19..=24).contains(&text.len()) && bytes.all(|(at, byte)| is_time(at, byte)) && text > "2026-06"
}

type Tables = BTreeMap<String, Vec<String>>;

/// The rows of a table as the vectors have them.
fn lines(repo: Ctx<'_>, table: &str) -> anyhow::Result<Vec<String>> {
    let mut statement = repo.conn.prepare(&format!("SELECT * FROM {table}"))?;
    let columns = statement.column_count();
    let version = statement.column_names().position(|name| name == "version");
    let rows = statement.query_map([], |row| {
        let value = |at| {
            Ok(match row.get_ref(at)? {
                // Drawn at random.
                _ if Some(at) == version => json!("version"),
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => floway_json::js_number(value),
                ValueRef::Text(text) => match String::from_utf8_lossy(text) {
                    text if is_now(&text) => json!("now"),
                    text => json!(text),
                },
                ValueRef::Blob(bytes) => json!({ "hex": floway_json::encode_hex(bytes) }),
            })
        };
        (0..columns).map(value).collect::<rusqlite::Result<Vec<Value>>>()
    })?;
    let rows = rows.map(|row| Ok(serde_json::to_string(&row?)?));
    let mut rows = rows.collect::<anyhow::Result<Vec<_>>>()?;
    rows.sort_unstable();
    Ok(rows)
}

/// Puts the rows into the table that belong there.
fn restore(repo: Ctx<'_>, table: &str, rows: &[String]) -> anyhow::Result<()> {
    repo.conn
        .execute_batch(&format!("PRAGMA foreign_keys = OFF; DELETE FROM {table}"))?;
    for row in rows {
        let values: Vec<Value> = serde_json::from_str(row)?;
        let values: Vec<SqlValue> = values
            .into_iter()
            .map(|value| match value {
                Value::Null => SqlValue::Null,
                Value::String(text) if text == "version" => SqlValue::Integer(1),
                Value::String(text) => SqlValue::Text(text),
                Value::Number(number) => number
                    .as_i64()
                    .map_or_else(|| SqlValue::Real(number.as_f64().unwrap()), SqlValue::Integer),
                _ => panic!("a blob"),
            })
            .collect();
        let places = vec!["?"; values.len()].join(", ");
        repo.conn.execute(
            &format!("INSERT INTO {table} VALUES ({places})"),
            rusqlite::params_from_iter(values),
        )?;
    }
    repo.conn.execute_batch("PRAGMA foreign_keys = ON")?;
    Ok(())
}

struct Server {
    world: Arc<World>,
    repo: Repo,
    outside: Outside,
    broker: DumpBroker,
    tables: Vec<String>,
    /// By the variables of its environment.
    routers: HashMap<BTreeMap<String, String>, Router>,
    _files: tempfile::TempDir,
}

impl Server {
    async fn new(tables: Vec<String>) -> Self {
        let db = SqlDatabase::open_in_memory().unwrap();
        let migrated = db.call(|conn| {
            apply_migrations(conn, &MigrationSource::Embedded)?;
            Ok(())
        });
        migrated.await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let world = Arc::new(World::default());
        Self {
            repo: Repo::new(db, FileStore::open(directory.path()).unwrap(), world.clone()),
            world,
            outside: Outside::default(),
            broker: DumpBroker::default(),
            tables,
            routers: HashMap::new(),
            _files: directory,
        }
    }

    fn router(&mut self, env: &BTreeMap<String, String>) -> Router {
        let (repo, outside, broker) = (&self.repo, &self.outside, &self.broker);
        let made = self.routers.entry(env.clone()).or_insert_with(|| {
            let admin_key = env.get("ADMIN_KEY").filter(|key| !key.is_empty());
            let is_production = env.get("NODE_ENV").is_some_and(|name| name == "production");
            let runtime_location = env["RUNTIME_LOCATION"].to_uppercase();
            let vendors = vendors();
            let environment = Environment {
                repo: repo.clone(),
                files: Arc::new(repo.files().clone()),
                auth: Auth::new(repo.clone(), admin_key.map(String::as_str), is_production),
                upstreams: vendors.runtime,
                dial: DialEnvironment {
                    repo: repo.clone(),
                    transport: Arc::new(outside.clone()),
                    runtime_location: Some(runtime_location.clone()),
                },
                external: Arc::new(outside.clone()),
                external_resources: Arc::new(outside.clone()),
                images: Arc::new(CachedImageProcessor::new(repo.clone())),
                dumps: Dumps {
                    store: DumpStore::new(repo.clone()),
                    broker: broker.clone(),
                },
                codex_catalogs: CodexCatalogs::default(),
                sticky_sessions: Default::default(),
                runtime_location,
            };
            Gateway::with_environment(environment, vendors.control_planes, Env::from_map(env.clone())).router()
        });
        made.clone()
    }

    async fn sql(&self, sql: String) {
        let run = self.repo.call(move |repo| Ok(repo.conn.execute_batch(&sql)?));
        run.await.unwrap();
    }

    async fn contents(&self) -> Tables {
        let tables = self.tables.clone();
        let read = self.repo.call(move |repo| {
            let rows = tables.into_iter().map(|table| {
                let rows = lines(repo, &table)?;
                Ok((table, rows))
            });
            rows.collect::<anyhow::Result<Tables>>()
        });
        read.await.unwrap()
    }
}

fn is_internal(status: u16, body: &Value) -> bool {
    status == 500 && body["error"]["type"] == "internal_error"
}

/// The first of the issues that a `ZodError` lists.
fn zod_issue(message: &str) -> Option<String> {
    let issues: Vec<Value> = serde_json::from_str(message).ok()?;
    Some(issues.first()?["message"].as_str()?.to_owned())
}

/// Recorded requests have their upstream after their status when they are
/// announced and at the end when they are listed. Here it is always at the end.
fn upstream_last(data: &str) -> String {
    let mut data: Value = serde_json::from_str(data).unwrap();
    let dump = data.as_object_mut().unwrap();
    if let Some(upstream) = dump.shift_remove("upstream") {
        dump.insert("upstream".to_owned(), upstream);
    }
    data.to_string()
}

/// Without the identifiers of devices that are made up for ChatGPT accounts,
/// in JSON or in JSON as a string, and without what is wrong with a text that
/// is not JSON.
fn comparable(text: &str) -> String {
    static DEVICE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(openaiDeviceId\\?":\\?")[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}"#).unwrap());
    static SYNTAX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"Unexpected (token [^\n]{1,60}? is not valid JSON|end of JSON input)",
            r"|(expected (value|ident)|EOF while parsing a \w+|trailing characters) at line \d+ column \d+"
        ))
        .unwrap()
    });
    SYNTAX.replace_all(&DEVICE.replace_all(text, "${1}uuid"), "not JSON")
}

/// The members of its objects in alphabetical order.
fn sorted(value: Value) -> Value {
    match value {
        Value::Array(items) => items.into_iter().map(sorted).collect(),
        Value::Object(members) => {
            let members: BTreeMap<_, _> = members.into_iter().map(|(name, value)| (name, sorted(value))).collect();
            Value::Object(members.into_iter().collect())
        }
        other => other,
    }
}

fn tells_of_upstreams(path: &str) -> bool {
    path.starts_with("/api/upstreams") || path.starts_with("/api/export")
}

/// The body of a response without what each implementation has its own of.
fn settled(path: &str, status: u16, body: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(body).into_owned();
    if let Some((what, _)) = text.split_once("Invalid regular expression: ") {
        // What is wrong with it has other words in each implementation.
        text = format!("{what}Invalid regular expression");
    }
    if text.starts_with("event: ") {
        let lines = text.lines().map(|line| match line.strip_prefix("data: ") {
            Some(data) => upstream_last(data),
            None => line.to_owned(),
        });
        return lines.collect::<Vec<_>>().join("\n");
    }
    let Ok(mut parsed) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    if is_internal(status, &parsed) {
        let message = parsed["error"]["message"].as_str().unwrap_or_default();
        // What is stored cannot be read. Zod lists everything that is wrong.
        let is_malformed = zod_issue(message).is_some() || message.contains(" is malformed: ");
        return format!("internal error: {}", if is_malformed { "malformed" } else { message });
    }
    if parsed["error"]["name"] == "ZodError" {
        // Agent Setup alone answers with every issue, and not in the shape of
        // the other routes.
        let issue = parsed["error"]["message"].as_str().and_then(zod_issue);
        return json!({ "error": issue.unwrap() }).to_string();
    }
    if tells_of_upstreams(path) {
        // The members of a configuration, a state and a list of options are in
        // the order of each implementation.
        return sorted(parsed).to_string();
    }
    let Some(runtime) = parsed.get_mut("runtime").and_then(Value::as_object_mut) else {
        return text;
    };
    // `/api/system/status`.
    for measured in ["nodeVersion", "uptimeSeconds", "memoryRssBytes", "heapUsedBytes"] {
        if let Some(value) = runtime.get_mut(measured) {
            *value = json!("measured");
        }
    }
    parsed.to_string()
}

/// Headers that the server puts on by itself.
const OF_THE_CONNECTION: [&str; 3] = ["connection", "content-length", "transfer-encoding"];

/// `DumpMetadata`, which nothing but this reads.
fn published(mut dump: Value) -> DumpMetadata {
    let upstream = dump.as_object_mut().unwrap().shift_remove("upstream").unwrap();
    let text = |name: &str| upstream[name].as_str().map(str::to_owned);
    DumpMetadata {
        persisted: serde_json::from_value(dump).unwrap(),
        upstream: text("id").map(|id| DumpUpstreamRef {
            id,
            name: text("name").unwrap(),
            kind: text("kind").unwrap(),
            hue: upstream["hue"].as_i64().unwrap(),
        }),
    }
}

fn unbase64(text: &str) -> Vec<u8> {
    floway_json::decode_canonical_base64(text).unwrap()
}

/// Lets what goes on after a response come to its end.
async fn settle() {
    let metrics = tokio::runtime::Handle::current().metrics();
    let patience = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while metrics.num_alive_tasks() > 0 && std::time::Instant::now() < patience {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// Sessions without the seconds they were last seen at: of the requests of one
/// minute only the first is written down here, and every one of them there.
fn to_the_minute(sessions: &[String]) -> Vec<Value> {
    let minute = |row: &String| {
        let mut row: Value = serde_json::from_str(row).unwrap();
        row[3] = row[3].as_str().unwrap()[.."2026-01-01T00:00".len()].into();
        row
    };
    sessions.iter().map(minute).collect()
}

/// Which cases differ.
async fn replay(name: &str, text: &str) -> Vec<usize> {
    let vectors: Vectors = serde_json::from_str(text).unwrap();
    let setup = vectors.setup.join(";\n");
    let mut server = Server::new(vectors.tables).await;
    for (key, body) in &vectors.files {
        server.repo.files().put_blocking(key, &unbase64(body)).unwrap();
    }
    // As the TypeScript implementation does, which lets everyone register by OAuth.
    server
        .sql("INSERT INTO registration_settings (id, enabled, invitation_required) VALUES (1, 1, 0)".to_owned())
        .await;
    let mut expected = Tables::new();
    let mut failures = Vec::new();
    for (index, mut case) in vectors.cases.into_iter().enumerate() {
        server.world.now.store(case.at, Ordering::Relaxed);
        if case.reset {
            server.sql(setup.clone()).await;
            expected = server.contents().await;
        }
        server.world.drawn.store(case.drawn, Ordering::Relaxed);
        *server.outside.script.lock().unwrap() = case.exchanges.into();
        let Request {
            path,
            method,
            headers,
            body,
        } = case.request;
        let mut request = http::Request::builder().method(&*method).uri(&path);
        for (name, value) in &headers {
            request = request.header(name, http::HeaderValue::from_bytes(value.as_bytes()).unwrap());
        }
        let body = unbase64(&body);
        let request = request.body(Body::from(body.clone())).unwrap();
        let response = server.router(&case.env).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let mut answered: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter(|(name, _)| !OF_THE_CONNECTION.contains(&name.as_str()))
            .map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
            .collect();
        answered.sort();
        for (key, dumps) in case.published {
            for dump in dumps {
                server.broker.publish(&key, published(dump));
            }
            server.broker.close(&key);
        }
        let mut answer = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        settle().await;
        if method == "HEAD" {
            // Which the server does not send.
            answer.clear();
        }

        let mut differences = std::mem::take(&mut *server.outside.differences.lock().unwrap());
        let mut compare = |what: &str, theirs: &dyn std::fmt::Display, ours: &dyn std::fmt::Display| {
            let (theirs, ours) = (comparable(&theirs.to_string()), comparable(&ours.to_string()));
            if theirs != ours {
                differences.push(format!("{what}\n  - {theirs}\n  + {ours}"));
            }
        };
        compare("status", &case.response.status, &status);
        if let Some(hash) = case.response.body.strip_prefix("sha256:") {
            let told = match tells_of_upstreams(&path) {
                true => sorted(serde_json::from_slice(&answer).unwrap())
                    .to_string()
                    .into_bytes(),
                false => answer.to_vec(),
            };
            let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &told);
            compare("hash of the body", &hash, &floway_json::encode_hex(digest.as_ref()));
            case.response.body = floway_json::encode_base64(&answer);
        }
        let said = settled(&path, case.response.status, &unbase64(&case.response.body));
        // What JavaScript says of a missing property is not repeated, only that
        // the request is refused.
        if !said.contains(r#""error":"Cannot read properties of "#) {
            compare("body", &said, &settled(&path, status, &answer));
        }
        let mut headers = case.response.headers;
        headers.retain(|(name, _)| !OF_THE_CONNECTION.contains(&name.as_str()));
        headers.sort();
        compare("headers", &format!("{headers:?}"), &format!("{answered:?}"));
        for left in server.outside.script.lock().unwrap().drain(..) {
            compare("not sent", &format!("{:?}", left.sent), &"");
        }
        for (table, gone, added) in case.changes {
            let rows = expected.get_mut(&table).unwrap();
            for row in gone {
                let at = rows.iter().position(|known| *known == row);
                rows.remove(at.expect("a row that was there"));
            }
            rows.extend(added);
            rows.sort_unstable();
        }
        let found = server.contents().await;
        for (table, rows) in &expected {
            if found[table] == *rows || table == "sessions" && to_the_minute(&found[table]) == to_the_minute(rows) {
                continue;
            }
            if path == "/api/import" && case.response.status == 500 {
                // An import that fails leaves nothing behind here, and what came
                // before the failure there.
                let (table, rows) = (table.clone(), rows.clone());
                let restored = server.repo.call(move |repo| restore(repo, &table, &rows));
                restored.await.unwrap();
                continue;
            }
            let without = |rows: &[String], others: &[String]| {
                let rows = rows.iter().filter(|row| !others.contains(row));
                rows.cloned().collect::<Vec<_>>().join("\n    ")
            };
            let theirs = without(rows, &found[table]);
            compare(table, &theirs, &without(&found[table], rows));
            let (table, rows) = (table.clone(), rows.clone());
            let restored = server.repo.call(move |repo| restore(repo, &table, &rows));
            restored.await.unwrap();
        }
        if !differences.is_empty() {
            failures.push(index);
            println!(
                "=== {name} {index}: {method} {path}\n{headers:?}\n{}\n{}",
                String::from_utf8_lossy(&body),
                differences.join("\n")
            );
        }
    }
    println!("{name}: {} requests differ", failures.len());
    failures
}

macro_rules! suites {
    ($($name:ident: $file:literal $(except [$($departure:literal),+])?),+ $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            if std::env::var("FLOWAY_CONTROL_PLANE_VECTORS").is_ok() {
                return;
            }
            let departures: &[usize] = &[$($($departure),+)?];
            assert_eq!(replay(stringify!($name), include_str!($file)).await, departures);
        }
    )+};
}

suites! {
    sign_in: "sign-in.generated.json",
    people: "people.generated.json",
    settings: "settings.generated.json",
    oauth: "oauth.generated.json",
    proxies: "proxies.generated.json",
    // Users ask here who may not see the upstreams that served them; see
    // `hidden_upstreams`.
    monitoring: "monitoring.generated.json" except [16, 19, 26, 27, 31, 34, 35],
    tools: "tools.generated.json",
    // The kinds of upstreams are told here, and Node has no `aistudio`.
    upstreams: "upstreams.generated.json" except [31, 35],
    upstream_actions: "upstream-actions.generated.json",
    transfer: "transfer.generated.json",
}

/// The dashboard lists the models of an upstream it just created, while the
/// server does so by itself. The one that is stored second has its answer too.
#[tokio::test]
async fn listings_of_models_that_meet() {
    let mut server = Server::new(Vec::new()).await;
    server.world.now.store(1_800_000_000_000, Ordering::Relaxed);
    server.outside.together = Some(Arc::new(tokio::sync::Barrier::new(2)));
    let listing = Exchange {
        sent: Sent {
            url: "up.example:443 -> https://up.example:443/v1/models".to_owned(),
            method: "GET".to_owned(),
            ..Sent::default()
        },
        answer: Answer {
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: Some(r#"{"object":"list","data":[{"id":"gpt-5","object":"model"}]}"#.to_owned()),
            ..Answer::default()
        },
    };
    server.outside.script.lock().unwrap().extend([listing.clone(), listing]);
    let env = [("ADMIN_KEY", "secret"), ("RUNTIME_LOCATION", "LOCAL")];
    let router = server.router(&env.map(|(name, value)| (name.to_owned(), value.to_owned())).into());
    let ask = |path: String, body: Value| {
        let request = http::Request::post(path)
            .header("x-floway-admin-key", "secret")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let router = router.clone();
        async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };
    let upstream = json!({
        "kind": "custom",
        "name": "New",
        "hue": 0,
        // So that the only listings are those asked for below.
        "enabled": false,
        "config": {
            "baseUrl": "https://up.example",
            "apiKey": "key",
            "authStyle": "bearer",
            "endpoints": { "openaiChatCompletions": {} },
            "ingressHeadersRules": [],
            "modelsFetch": { "enabled": true, "authStyle": "bearer" },
        },
    });
    let (status, created) = ask("/api/upstreams".to_owned(), upstream).await;
    assert_eq!(status, 201, "{created}");
    let path = format!("/api/upstreams/{}/list-models", created["id"].as_str().unwrap());
    let both = tokio::join!(ask(path.clone(), json!({})), ask(path, json!({})));
    for (status, listed) in <[_; 2]>::from(both) {
        assert_eq!(status, 200, "{listed}");
        assert_eq!(listed["data"][0]["upstreamModelId"], "gpt-5", "{listed}");
    }
}

/// The files that the environment names.
#[tokio::test]
async fn named_vectors() {
    let Ok(files) = std::env::var("FLOWAY_CONTROL_PLANE_VECTORS") else {
        return;
    };
    let mut failures = 0;
    for file in files.split(',') {
        failures += replay(file, &std::fs::read_to_string(file).unwrap()).await.len();
    }
    assert_eq!(failures, 0);
}
