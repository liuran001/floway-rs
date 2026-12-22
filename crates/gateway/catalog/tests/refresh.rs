//! Refreshing stored listings, after `models-cache_test.ts` and
//! `models-refresh_test.ts` of `gateway/catalog`.

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use floway_gateway_catalog::{
    MODEL_CATALOG_REVISION, ModelsRefreshError, ModelsRefreshOutcome, ModelsRefresher, Publication,
};
use floway_gateway_dial::{DialEnvironment, ProxyEntry, Transport};
use floway_gateway_repo::upstreams::{StoredUpstreamRecord, UpstreamModelSource, UpstreamModelsCacheError};
use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_http::{
    BoxFuture, FetchRequest, HttpError, HttpRequest, HttpResponse, RequestBody, ResponseBody, WebSocketConnection,
};
use floway_platform::FileStore;
use floway_proxy::{ProxyRequestTarget, WebSocketRequest};
use floway_upstream_runtime::models_fetch::fetch_upstream_models;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, UpstreamRegistry};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::UpstreamOptionValues;
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::{Value, json};

const START: i64 = 1_800_000_000_000;

struct Clock(AtomicI64, AtomicUsize);

impl RepoEnv for Clock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }

    fn fill_random(&self, buf: &mut [u8]) {
        // Versions are drawn until one is new.
        buf.fill(self.1.fetch_add(1, Ordering::Relaxed) as u8);
    }
}

/// Answers every request with one status and body.
struct Answers {
    answer: Mutex<(u16, String)>,
    requests: AtomicUsize,
}

impl Transport for Answers {
    fn direct_fetch(&self, _: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let (status, body) = self.answer.lock().unwrap().clone();
        let body = futures_util::stream::iter([Ok(Bytes::from(body))]);
        Box::pin(async move {
            Ok(HttpResponse {
                status,
                status_text: String::new(),
                headers: [(http::header::SERVER, http::HeaderValue::from_static("up s3cret"))]
                    .into_iter()
                    .collect(),
                body: ResponseBody::from_stream(Box::pin(body)),
            })
        })
    }

    fn direct_connect<'a>(
        &'a self,
        _: &'a ProxyRequestTarget,
        _: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        self.direct_fetch(FetchRequest {
            url: String::new(),
            method: String::new(),
            headers: Vec::new(),
            body: None,
        })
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
        _: &'a ProxyRequestTarget,
        _: &'a WebSocketRequest,
    ) -> BoxFuture<'a, Result<WebSocketConnection, HttpError>> {
        unreachable!()
    }
}

/// Lists the ids in the upstream's answer, and the manual rows.
struct TestUpstream(&'static str, UpstreamCatalogMode);

fn model(id: &str) -> UpstreamModel {
    serde_json::from_value(json!({
        "id": id, "limits": {}, "kind": "generation", "endpoints": { "openaiResponses": {} }, "upstreamModelId": id,
        "opaqueBlobCompatibilityScope": { "bindToUpstream": true }, "options": {},
    }))
    .unwrap()
}

impl Upstream for TestUpstream {
    fn kind(&self) -> &'static str {
        self.0
    }

    fn default_options(&self) -> UpstreamOptionValues {
        UpstreamOptionValues::default()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode {
        self.1
    }

    fn pipelines(&self) -> &UpstreamPipelines {
        unreachable!()
    }

    fn requires_network_for_models(&self, config: &Value) -> anyhow::Result<bool> {
        Ok(self.1 != UpstreamCatalogMode::LocalManual && config["offline"].is_null())
    }

    fn get_models<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        manual_models: &'c [UpstreamModelConfig],
        access: UpstreamAccess,
    ) -> BoxFuture<'c, anyhow::Result<Vec<UpstreamModel>>> {
        Box::pin(async move {
            let mut models: Vec<_> = manual_models
                .iter()
                .map(|manual| model(&manual.upstream_model_id))
                .collect();
            if self.requires_network_for_models(&record.config)? || record.config["offline"] == "but asks" {
                let request = FetchRequest {
                    url: "https://up.example/models".into(),
                    method: "GET".into(),
                    headers: vec![("x-api-key".into(), "s3cret".into())],
                    body: Some(RequestBody::Bytes(Bytes::new())),
                };
                let listed = fetch_upstream_models(access.fetcher.fetch(request), |body| {
                    let ids = body.as_array()?.iter();
                    ids.map(|id| id.as_str().map(model)).collect::<Option<Vec<_>>>()
                });
                models.extend(listed.await?);
            }
            if record.config["broken"] == true {
                anyhow::bail!("no such field for s3cret");
            }
            Ok(models)
        })
    }
}

struct Fixture {
    repo: Repo,
    clock: Arc<Clock>,
    upstream: Arc<Answers>,
    refresher: ModelsRefresher,
    _files: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let db = SqlDatabase::open_in_memory().unwrap();
        db.call(|conn| {
            apply_migrations(conn, &MigrationSource::Embedded)?;
            Ok(())
        })
        .await
        .unwrap();
        let files = tempfile::tempdir().unwrap();
        let clock = Arc::new(Clock(AtomicI64::new(START), AtomicUsize::new(0)));
        let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), clock.clone());
        let upstream = Arc::new(Answers {
            answer: Mutex::new((200, r#"["a","b"]"#.into())),
            requests: AtomicUsize::new(0),
        });
        let refresher = ModelsRefresher {
            registry: UpstreamRegistry::new(vec![
                Arc::new(TestUpstream("custom", UpstreamCatalogMode::Hybrid)),
                Arc::new(TestUpstream("copilot", UpstreamCatalogMode::Remote)),
                Arc::new(TestUpstream("azure", UpstreamCatalogMode::LocalManual)),
            ]),
            dial: DialEnvironment {
                repo: repo.clone(),
                transport: upstream.clone(),
                runtime_location: None,
            },
        };
        Self {
            repo,
            clock,
            upstream,
            refresher,
            _files: files,
        }
    }

    async fn insert(&self, id: &str, kind: &str, config: Value, more: &str) -> StoredUpstreamRecord {
        let sql = format!(
            "INSERT INTO upstreams (id, kind, name, created_at, updated_at, config_json, hue) \
             VALUES ('{id}', '{kind}', '{id}', 'x', 'x', '{config}', 0); {more}"
        );
        self.sql(sql).await;
        self.get(id).await
    }

    async fn sql(&self, sql: String) {
        self.repo
            .call(move |repo| Ok(repo.conn.execute_batch(&sql)?))
            .await
            .unwrap();
    }

    async fn get(&self, id: &str) -> StoredUpstreamRecord {
        let id = id.to_owned();
        self.repo
            .call(move |repo| repo.upstreams().get_by_id(&id))
            .await
            .unwrap()
            .unwrap()
    }

    async fn models(&self, id: &str) -> Vec<String> {
        let sql = "SELECT model_id FROM upstream_models WHERE upstream_id = ? ORDER BY rowid";
        let id = id.to_owned();
        self.repo
            .call(move |repo| repo.all(sql, [id], |row| row.get(0)))
            .await
            .unwrap()
    }

    fn answer(&self, status: u16, body: &str) {
        *self.upstream.answer.lock().unwrap() = (status, body.to_owned());
    }

    fn requests(&self) -> usize {
        self.upstream.requests.load(Ordering::Relaxed)
    }
}

fn is_published(outcome: &ModelsRefreshOutcome) -> bool {
    let ModelsRefreshOutcome::Discovered { publication, .. } = outcome else {
        return false;
    };
    matches!(publication, Publication::Published { .. })
}

#[tokio::test]
async fn a_listing_is_stored_and_kept_until_it_is_due() {
    let fixture = Fixture::new().await;
    let stored = fixture.insert("u1", "copilot", json!({}), "").await;
    let outcome = fixture.refresher.refresh("u1", stored.version).await.unwrap();
    assert!(is_published(&outcome));
    assert_eq!(fixture.models("u1").await, ["a", "b"]);
    let stored = fixture.get("u1").await;
    assert_eq!(stored.models_cache.revision, Some(MODEL_CATALOG_REVISION));
    assert_eq!(stored.models_cache.fetched_at, Some(START));

    for (after, due) in [(599_999, false), (600_000, true)] {
        fixture.clock.0.store(START + after, Ordering::Relaxed);
        let outcome = fixture.refresher.refresh("u1", stored.version).await.unwrap();
        assert_eq!(is_published(&outcome), due);
        assert_eq!(outcome == ModelsRefreshOutcome::NotDue, !due);
    }
    assert_eq!(fixture.requests(), 2);
    // When asked, at any time.
    let version = fixture.get("u1").await.version;
    assert!(is_published(
        &fixture.refresher.refresh_now("u1", version).await.unwrap()
    ));
    assert_eq!(fixture.requests(), 3);
}

#[tokio::test]
async fn entries_say_whether_the_operator_or_the_upstream_listed_them() {
    let fixture = Fixture::new().await;
    for (kind, id) in [("custom", "u1"), ("azure", "u2")] {
        let manual = format!(
            "INSERT INTO upstream_manual_models (upstream_id, position, upstream_model_id, public_model_id, kind, config_json) \
             VALUES ('{id}', 0, 'm', 'm', 'generation', '{{\"upstreamModelId\":\"m\",\"kind\":\"generation\",\"endpoints\":{{\"openaiResponses\":{{}}}}}}')"
        );
        let stored = fixture.insert(id, kind, json!({}), &manual).await;
        let outcome = fixture.refresher.refresh(id, stored.version).await.unwrap();
        let ModelsRefreshOutcome::Discovered { entries, .. } = outcome else {
            panic!("{outcome:?}")
        };
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| (entry.model.id.as_str(), entry.source))
            .collect();
        let (manual, auto) = (UpstreamModelSource::Manual, UpstreamModelSource::Auto);
        match kind {
            "custom" => assert_eq!(entries, [("m", manual), ("a", auto), ("b", auto)]),
            _ => assert_eq!(entries, [("m", manual)]),
        }
    }
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn failures_are_stored_without_credentials_and_retried_later_each_time() {
    let fixture = Fixture::new().await;
    let stored = fixture.insert("u1", "copilot", json!({}), "").await;
    fixture.answer(401, r#" {"error": "bad key s3cret"} "#);
    let mut now = START;
    for (failures, minutes) in [1, 5, 30, 120, 120].into_iter().enumerate() {
        fixture.clock.0.store(now, Ordering::Relaxed);
        let error = fixture.refresher.refresh("u1", stored.version).await.unwrap_err();
        let ModelsRefreshError::Unavailable { message, response } = error else {
            panic!("{error:?}")
        };
        assert_eq!(
            message,
            "HTTP 401: {\n  \"error\": \"bad key [REDACTED]\"\n}\n\nserver: up [REDACTED]"
        );
        assert_eq!(
            response.unwrap().headers,
            [("server".to_owned(), "up [REDACTED]".to_owned())]
        );
        let last_error = fixture.get("u1").await.models_cache.last_error;
        let failure_count = failures as i64 + 1;
        assert_eq!(
            last_error,
            Some(UpstreamModelsCacheError {
                message,
                at: now,
                failure_count
            })
        );

        now += minutes * 60_000;
        fixture.clock.0.store(now - 1, Ordering::Relaxed);
        let requests = fixture.requests();
        let outcome = fixture.refresher.refresh("u1", stored.version).await.unwrap();
        assert_eq!(outcome, ModelsRefreshOutcome::Backoff);
        fixture.refresher.refresh_all().await.unwrap();
        assert_eq!(fixture.requests(), requests);
    }
    // The scheduled one goes on when its time comes, and success clears the
    // failures.
    fixture.answer(200, r#"["c"]"#);
    fixture.clock.0.store(now, Ordering::Relaxed);
    fixture.refresher.refresh_all().await.unwrap();
    assert_eq!(fixture.models("u1").await, ["c"]);
    assert_eq!(fixture.get("u1").await.models_cache.last_error, None);
}

#[tokio::test]
async fn every_failure_is_told_without_credentials() {
    let fixture = Fixture::new().await;
    for (id, config, answer, message) in [
        ("shape", json!({}), "{}", "Invalid /models response shape"),
        ("own", json!({ "broken": true }), "[]", "no such field for [REDACTED]"),
        (
            "local",
            json!({ "offline": "but asks" }),
            "[]",
            "Unexpected network fetch while refreshing a local-only upstream catalog",
        ),
    ] {
        let stored = fixture.insert(id, "custom", config, "").await;
        fixture.answer(200, answer);
        let error = fixture.refresher.refresh_now(id, stored.version).await.unwrap_err();
        assert_eq!(error.to_string(), message);
        assert!(!format!("{error:?}").contains("s3cret"));
        let last_error = fixture.get(id).await.models_cache.last_error.unwrap();
        assert_eq!(last_error.message, message);
    }
}

#[tokio::test]
async fn a_long_failure_is_cut_when_stored() {
    let fixture = Fixture::new().await;
    let stored = fixture.insert("u1", "copilot", json!({}), "").await;
    fixture.answer(500, &"s3cret".repeat(2_048));
    let error = fixture
        .refresher
        .refresh("u1", stored.version)
        .await
        .unwrap_err()
        .to_string();
    let last_error = fixture.get("u1").await.models_cache.last_error.unwrap();
    assert!(
        error.len() < 13_000 && error.starts_with("HTTP 500: [REDACTED][REDACTED]"),
        "{error}"
    );
    assert_eq!(last_error.message, error);
}

#[tokio::test]
async fn an_unusable_proxy_stops_what_the_operator_asked_for_and_is_not_stored() {
    let fixture = Fixture::new().await;
    let list = r#"UPDATE upstreams SET proxy_fallback_list_json = '[{"id":"gone"}]' WHERE id = 'u1'"#;
    fixture.insert("u1", "copilot", json!({}), list).await;
    let stored = fixture.get("u1").await;
    let error = fixture.refresher.refresh_now("u1", stored.version).await.unwrap_err();
    assert!(
        matches!(&error, ModelsRefreshError::InvalidProxy(message) if message == "unknown proxy id in fallback list: gone")
    );
    assert_eq!(fixture.get("u1").await.models_cache.last_error, None);
    assert!(fixture.refresher.refresh("u1", stored.version).await.is_err());
    assert!(fixture.get("u1").await.models_cache.last_error.is_some());
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn what_changed_or_is_unknown_is_left_alone() {
    let fixture = Fixture::new().await;
    let stored = fixture.insert("u1", "copilot", json!({}), "").await;
    for (id, version) in [("u1", stored.version + 1), ("gone", 1)] {
        let outcome = fixture.refresher.refresh_now(id, version).await.unwrap();
        assert_eq!(outcome, ModelsRefreshOutcome::Superseded);
    }
    let unknown = fixture.insert("u2", "retired", json!({}), "").await;
    let outcome = fixture.refresher.refresh("u2", unknown.version).await.unwrap();
    assert_eq!(outcome, ModelsRefreshOutcome::NotDue);
    let error = fixture.refresher.refresh_now("u2", unknown.version).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Upstream \"retired\" is not registered in upstreamRegistry"
    );
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn a_listing_that_cannot_be_stored_is_no_failure_of_the_upstream() {
    let fixture = Fixture::new().await;
    let stored = fixture.insert("u1", "copilot", json!({}), "").await;
    fixture
        .sql("CREATE TRIGGER t BEFORE INSERT ON upstream_models BEGIN SELECT RAISE(ABORT, 'full'); END".into())
        .await;
    let error = fixture.refresher.refresh("u1", stored.version).await.unwrap_err();
    assert!(format!("{error:?}").contains("full"), "{error:?}");
    assert_eq!(fixture.get("u1").await.models_cache.last_error, None);
}

#[tokio::test]
async fn saving_an_upstream_refreshes_it_in_the_background() {
    let fixture = Fixture::new().await;
    let stored = fixture.insert("u1", "copilot", json!({}), "").await;
    fixture.refresher.schedule(&stored).unwrap();
    let offline = fixture.insert("u2", "custom", json!({ "offline": true }), "").await;
    fixture.refresher.schedule(&offline).unwrap();
    for _ in 0..200 {
        if !fixture.models("u1").await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(fixture.models("u1").await, ["a", "b"]);
    assert_eq!(fixture.requests(), 1);
}
