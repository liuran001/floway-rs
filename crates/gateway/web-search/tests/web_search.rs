//! Repeats the searches of `scripts/golden/web-search.mts` against the same
//! answers and compares requests, results, texts and usage with the TypeScript
//! implementation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use floway_gateway_contracts::web_search::WebSearchBackendName;
use floway_gateway_repo::settings::{ApiKeySetting, WebSearchConfig};
use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_gateway_web_search::config::{default_web_search_config, parse_web_search_config, save_web_search_config};
use floway_gateway_web_search::{
    BackendError, ConfiguredBackend, Coordinates, Operation, ResponseLength, SearchFilters, SearchRequest,
    SearchSession, UserLocation, WebSearchBackend, WebSearchService, assert_local_web_search_support,
    extract_url_hostname, normalize_domain_entry, test_connection, truncate_preserving_code_points,
};
use floway_http::{BoxFuture, FetchRequest, Fetcher, HttpError, HttpResponse, RequestBody, ResponseBody};
use floway_json::Json;
use floway_platform::FileStore;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Vectors {
    now: i64,
    cases: Vec<Case>,
    configs: Vec<Config>,
    hostnames: Vec<(String, Option<String>)>,
    entries: Vec<(String, Option<String>)>,
    /// JSON apart, since `Json` keeps halves of characters.
    cuts: Vec<String>,
}

#[derive(Deserialize)]
struct Config {
    input: Value,
    config: Option<Value>,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    kind: String,
    backend: String,
    #[serde(default)]
    key: String,
    request: Option<Asked>,
    #[serde(default)]
    filters: Filters,
    #[serde(default)]
    include_search_action_sources: bool,
    #[serde(default)]
    rounds: Vec<Value>,
    #[serde(default)]
    usage: Vec<(String, i64)>,
    answers: Vec<Answers>,
    requests: Vec<Value>,
    outcome: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asked {
    query: Option<String>,
    allowed_domains: Option<Vec<String>>,
    blocked_domains: Option<Vec<String>>,
    #[serde(default)]
    user_location: Location,
    language: Option<String>,
    max_results: Option<usize>,
    recency_days: Option<f64>,
    after: Option<i64>,
    before: Option<i64>,
    #[serde(default)]
    urls: Vec<String>,
    max_bytes: Option<usize>,
}

#[derive(Default, Deserialize)]
struct Location {
    country: Option<String>,
    coordinates: Option<At>,
}

#[derive(Deserialize)]
struct At {
    latitude: f64,
    longitude: f64,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filters {
    allowed_domains: Option<Vec<String>>,
    blocked_domains: Option<Vec<String>>,
    #[serde(default)]
    user_location: Location,
    max_results: Option<usize>,
}

#[derive(Deserialize)]
struct Answers {
    key: String,
    answers: Vec<Answer>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Answer {
    Response { status: u16, body: String },
    Failure { error: String },
}

/// Answers each request as told, in chunks that cut characters.
#[derive(Default)]
struct Backend {
    answers: HashMap<String, Vec<Answer>>,
    requests: Mutex<Vec<Value>>,
    asked: Mutex<HashMap<String, usize>>,
}

impl Fetcher for Backend {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        let body = match &request.body {
            None => Value::Null,
            Some(RequestBody::Bytes(bytes)) => std::str::from_utf8(bytes).unwrap().into(),
            Some(RequestBody::Replayable(_)) => unreachable!(),
        };
        let key = format!("{}\n{}", request.url, body.as_str().unwrap_or_default());
        let headers: serde_json::Map<_, _> = request
            .headers
            .into_iter()
            .map(|(name, value)| (name, value.into()))
            .collect();
        self.requests.lock().unwrap().push(json!({
            "url": request.url, "method": request.method, "headers": headers, "body": body,
        }));
        let at = {
            let mut asked = self.asked.lock().unwrap();
            let count = asked.entry(key.clone()).or_default();
            *count += 1;
            *count - 1
        };
        let answers = self
            .answers
            .get(&key)
            .unwrap_or_else(|| panic!("never asked by TypeScript: {key}"));
        let answer = match &answers[at.min(answers.len() - 1)] {
            Answer::Failure { error } => Err(HttpError::Local(error.clone())),
            Answer::Response { status, body } => {
                let body = floway_json::decode_canonical_base64(body).unwrap();
                let chunks: Vec<_> = body
                    .chunks(1_001)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect();
                Ok(HttpResponse {
                    status: *status,
                    status_text: String::new(),
                    headers: http_headers(),
                    body: ResponseBody::from_stream(Box::pin(futures_util::stream::iter(chunks))),
                })
            }
        };
        Box::pin(async { answer })
    }
}

fn http_headers() -> http::HeaderMap {
    http::HeaderMap::new()
}

struct Env(i64);

impl RepoEnv for Env {
    fn now_ms(&self) -> i64 {
        self.0
    }

    fn fill_random(&self, buf: &mut [u8]) {
        buf.fill(3);
    }
}

fn config(backend: &str, key: &str) -> WebSearchConfig {
    let key = || ApiKeySetting {
        api_key: key.to_owned(),
    };
    WebSearchConfig {
        backend: backend.to_owned(),
        tavily: key(),
        microsoft_web_iq: key(),
        jina: key(),
        ..default_web_search_config()
    }
}

/// As TypeScript has it: absent fields are no keys. Errors of bodies that are
/// no JSON differ, and do not occur.
fn failure(error: &BackendError) -> Value {
    json!({ "type": "error", "errorCode": error.code.as_str(), "message": error.message })
}

fn object(fields: &[(&str, Option<Value>)]) -> Value {
    let present = fields
        .iter()
        .filter_map(|(name, value)| Some(((*name).to_owned(), value.clone()?)));
    Value::Object(present.collect())
}

fn text(value: &Option<String>) -> Option<Value> {
    value.as_deref().map(Value::from)
}

fn location(location: &Location) -> UserLocation {
    UserLocation {
        country: location.country.clone(),
        coordinates: location.coordinates.as_ref().map(|at| Coordinates {
            latitude: at.latitude,
            longitude: at.longitude,
        }),
    }
}

async fn direct(backend: &WebSearchBackend, kind: &str, asked: &Asked) -> Value {
    let request = SearchRequest {
        query: asked.query.clone().unwrap_or_default(),
        allowed_domains: asked.allowed_domains.clone(),
        blocked_domains: asked.blocked_domains.clone(),
        user_location: location(&asked.user_location),
        language: asked.language.clone(),
        max_results: asked.max_results,
        recency_days: asked.recency_days,
        published_after: asked.after,
        published_before: asked.before,
    };
    match kind {
        "search" => match backend.search(&request).await {
            Err(error) => failure(&error),
            Ok(results) => {
                let results = results.iter().map(|result| {
                    let content = result
                        .content
                        .iter()
                        .map(|text| json!({ "type": "text", "text": text }));
                    object(&[
                        ("source", Some(result.source.as_str().into())),
                        ("title", Some(result.title.as_str().into())),
                        ("pageAge", text(&result.page_age)),
                        ("content", Some(content.collect())),
                    ])
                });
                json!({ "type": "ok", "results": results.collect::<Value>() })
            }
        },
        "searchImages" => match backend.search_images(&request).await {
            Err(error) => failure(&error),
            Ok(images) => {
                let images = images.iter().map(|image| {
                    object(&[
                        ("imageUrl", Some(image.image_url.as_str().into())),
                        ("sourceUrl", text(&image.source_url)),
                        ("title", text(&image.title)),
                        ("domain", text(&image.domain)),
                        ("description", text(&image.description)),
                    ])
                });
                json!({ "type": "ok", "images": images.collect::<Value>() })
            }
        },
        _ => match backend
            .fetch_pages(&asked.urls, asked.max_bytes.unwrap_or(10_240))
            .await
        {
            Err(error) => failure(&error),
            Ok(fetched) => {
                let pages = fetched.pages.iter().map(|page| {
                    object(&[
                        ("url", Some(page.url.as_str().into())),
                        ("title", text(&page.title)),
                        ("content", Some(page.content.as_str().into())),
                        ("truncated", Some(page.truncated.into())),
                        ("fullContentBytes", Some(page.full_content_bytes.into())),
                    ])
                });
                let failures = fetched.failures.iter().map(|failure| {
                    object(&[
                        ("url", Some(failure.url.as_str().into())),
                        ("errorCode", Some(failure.code.as_str().into())),
                        ("message", text(&failure.message)),
                    ])
                });
                json!({ "type": "ok", "pages": pages.collect::<Value>(), "failures": failures.collect::<Value>() })
            }
        },
    }
}

async fn session(case: &Case, repo: &Repo, fetcher: Arc<dyn Fetcher>) -> Value {
    let stored = serde_json::to_value(config(&case.backend, &case.key)).unwrap();
    save_web_search_config(repo, &stored).await.unwrap().unwrap();
    let filters = SearchFilters {
        allowed_domains: case.filters.allowed_domains.clone(),
        blocked_domains: case.filters.blocked_domains.clone(),
        user_location: location(&case.filters.user_location),
        max_results: case.filters.max_results,
    };
    let service = Arc::new(WebSearchService::new(repo.clone(), fetcher));
    let mut session = SearchSession::new(service, "k1", filters, case.include_search_action_sources, None);
    let mut outcomes = Vec::new();
    for round in &case.rounds {
        let Json::Object(commands) = Json::from(round.clone()) else {
            unreachable!()
        };
        let support = assert_local_web_search_support(&commands).err();
        session.response_length = ResponseLength::read(commands.get("response_length"));
        let operations = Operation::parse(Some(&commands)).unwrap();
        let pages = session.fetch(&operations).await.unwrap();
        let error = |error: anyhow::Error| json!({ "error": error.to_string() });
        let as_json = |call: floway_gateway_web_search::WebSearchCall| {
            let value = |json: &Json| -> Value { floway_json::from_js_text(&json.stringify().unwrap()).unwrap() };
            object(&[
                ("action", Some(value(&call.action))),
                ("results", Some(call.results.iter().map(value).collect())),
                ("outputText", text(&call.output_text)),
            ])
        };
        let mut calls = Vec::new();
        for operation in &operations {
            calls.push(json!([
                session.execute(operation, &pages).await.map_or_else(error, as_json),
                session
                    .execute_to_text(operation, &pages)
                    .await
                    .map_or_else(error, Value::from),
            ]));
        }
        operations_to_search(
            &mut outcomes,
            &session,
            &operations,
            support.map(|error| error.to_string()),
            calls,
            as_json,
        )
        .await;
    }
    outcomes.into()
}

async fn operations_to_search(
    outcomes: &mut Vec<Value>,
    session: &SearchSession,
    operations: &[Operation],
    support: Option<String>,
    calls: Vec<Value>,
    as_json: impl Fn(floway_gateway_web_search::WebSearchCall) -> Value,
) {
    let searches: Vec<_> = operations
        .iter()
        .filter(|operation| matches!(operation, Operation::Search { error: None, .. }))
        .cloned()
        .collect();
    let together = match searches.is_empty() {
        true => Value::Null,
        false => as_json(session.search_all(&searches).await.unwrap()),
    };
    outcomes.push(json!({ "support": support, "calls": calls, "together": together }));
}

/// Halves of characters are U+FFFD in the vectors as read here.
fn well_formed(value: Value) -> Value {
    match value {
        Value::String(text) => floway_json::string::to_well_formed(&text).into(),
        Value::Array(items) => items.into_iter().map(well_formed).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(name, value)| (name, well_formed(value)))
            .collect(),
        value => value,
    }
}

fn vectors() -> Vectors {
    let text = match std::env::var("FLOWAY_WEB_SEARCH_VECTORS") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("web-search.generated.json").to_owned(),
    };
    floway_json::from_js_text(&text).unwrap()
}

#[tokio::test(start_paused = true)]
async fn searches_as_typescript_does() {
    let vectors = vectors();
    for (index, mut case) in vectors.cases.into_iter().enumerate() {
        let place = format!("case {index}, {} {}", case.backend, case.kind);
        let answers = std::mem::take(&mut case.answers);
        let fetcher = Arc::new(Backend {
            answers: answers.into_iter().map(|entry| (entry.key, entry.answers)).collect(),
            ..Backend::default()
        });
        let outcome = match case.kind.as_str() {
            "connection" => {
                let config = config(&case.backend, &case.key);
                test_connection(&config, fetcher.clone()).await.unwrap()
            }
            "session" => {
                let db = SqlDatabase::open_in_memory().unwrap();
                let migrate = db.call(|conn| apply_migrations(conn, &MigrationSource::Embedded));
                migrate.await.unwrap();
                let files = tempfile::tempdir().unwrap();
                let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), Arc::new(Env(vectors.now)));
                let outcome = session(&case, &repo, fetcher.clone()).await;
                let usage = repo.call(|repo| {
                    repo.all(
                        "SELECT backend || ' ' || key_id || ' ' || action || ' ' || hour, requests FROM search_usage ORDER BY 1",
                        [],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                    )
                });
                assert_eq!(usage.await.unwrap(), case.usage, "{place}: usage");
                outcome
            }
            kind => {
                let resolved = ConfiguredBackend::resolve(&config(&case.backend, "key-1"), fetcher.clone());
                let ConfiguredBackend::Enabled(backend) = resolved.unwrap() else {
                    unreachable!()
                };
                assert_eq!(backend.name, case.backend.parse::<WebSearchBackendName>().unwrap());
                direct(&backend, kind, case.request.as_ref().unwrap()).await
            }
        };
        let mut requests = std::mem::take(&mut *fetcher.requests.lock().unwrap());
        requests.sort_by_key(Value::to_string);
        case.requests.sort_by_key(Value::to_string);
        assert_eq!(requests, case.requests, "{place}: requests");
        assert_eq!(json!({ "value": well_formed(outcome) }), case.outcome, "{place}");
    }
}

#[test]
fn configurations_and_domains_are_read_as_typescript_does() {
    let vectors = vectors();
    for case in vectors.configs {
        match parse_web_search_config(&case.input) {
            Ok(config) => assert_eq!(
                Some(serde_json::to_value(config).unwrap()),
                case.config,
                "{}",
                case.input
            ),
            Err(error) => assert_eq!(Some(error.to_string()), case.error, "{}", case.input),
        }
    }
    for (url, hostname) in vectors.hostnames {
        assert_eq!(extract_url_hostname(&url), hostname, "{url}");
    }
    for (domain, normalized) in vectors.entries {
        assert_eq!(normalize_domain_entry(&domain), normalized, "{domain}");
    }
    for cut in vectors.cuts {
        let read = floway_json::parse(&cut).unwrap();
        let [text, max, shorter] = read.as_array().unwrap() else {
            unreachable!()
        };
        let cut_to = truncate_preserving_code_points(text.as_str().unwrap(), max.as_f64().unwrap() as usize);
        assert_eq!(cut_to, shorter.as_str().unwrap(), "{cut}");
    }
}
