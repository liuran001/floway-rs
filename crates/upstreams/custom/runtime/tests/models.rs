//! How a listing in pages is followed. Port of the pagination tests in
//! `upstreams/custom/runtime/__tests__/fetch-models_test.ts`.

use std::sync::Arc;

use bytes::Bytes;
use floway_http::{BoxFuture, FetchRequest, Fetcher, HttpError, HttpResponse, ResponseBody};
use floway_upstream_custom::{CustomUpstream, KIND};
use floway_upstream_runtime::models_fetch::UpstreamModelsUnavailableError;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_runtime::services::{MutateState, UpstreamRuntimeRepo};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::record::UpstreamRecord;
use http::HeaderMap;
use parking_lot::Mutex;
use serde_json::{Value, json};

/// Answers a listing by the number of the request and its URL.
struct Provider<F> {
    answer: F,
    urls: Mutex<Vec<String>>,
}

impl<F: Fn(usize, &str) -> Value + Send + Sync> Fetcher for Provider<F> {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let mut urls = self.urls.lock();
            urls.push(request.url.clone());
            let body = Bytes::from((self.answer)(urls.len(), &request.url).to_string());
            Ok(HttpResponse {
                status: 200,
                status_text: String::new(),
                headers: HeaderMap::new(),
                body: ResponseBody::from_stream(Box::pin(futures_util::stream::once(async move { Ok(body) }))),
            })
        })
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

/// The ids listed, and what was asked for.
async fn list(
    models_fetch: Value,
    answer: impl Fn(usize, &str) -> Value + Send + Sync + 'static,
) -> (anyhow::Result<Vec<String>>, Vec<String>) {
    let record = UpstreamRecord {
        id: "up_custom".to_owned(),
        name: "Custom".to_owned(),
        kind: KIND.to_owned(),
        enabled: true,
        usage_refresh_interval_minutes: 0,
        config: json!({
            "baseUrl": "https://custom.example.com",
            "apiKey": "sk-test",
            "endpoints": { "openaiChatCompletions": {} },
            "ingressHeadersRules": [],
            "modelsFetch": models_fetch,
        }),
        state: Value::Null,
        sort_order: 0,
        created_at: "2026-12-28T00:00:00.000Z".to_owned(),
        updated_at: "2026-12-28T00:00:00.000Z".to_owned(),
        option_overrides: Default::default(),
        disabled_public_model_ids: Vec::new(),
        proxy_fallback_list: Vec::new(),
        model_prefix: None,
        hue: 120,
    };
    let provider = Arc::new(Provider {
        answer,
        urls: Mutex::default(),
    });
    let access = UpstreamAccess {
        fetcher: provider.clone(),
        repo: Arc::new(NoRepo),
    };
    let models = CustomUpstream::default().get_models(&record, &[], access).await;
    let ids = models.map(|models| models.into_iter().map(|model| model.id).collect());
    let urls = provider.urls.lock().clone();
    (ids, urls)
}

fn bearer() -> Value {
    json!({ "enabled": true, "authStyle": "bearer" })
}

fn is_unavailable(listed: &anyhow::Result<Vec<String>>) -> bool {
    listed
        .as_ref()
        .is_err_and(|error| error.is::<UpstreamModelsUnavailableError>())
}

#[tokio::test]
async fn follows_after_id_of_anthropic_and_keeps_the_query_of_the_endpoint() {
    let models_fetch = json!({ "enabled": true, "authStyle": "x-api-key", "endpoint": "/v1/models?limit=2&after_id=" });
    let (ids, urls) = list(models_fetch, |_, url| match url.rsplit_once("after_id=").unwrap().1 {
        "" => json!({
            "data": [{ "type": "model", "id": "claude-opus-4-6" }, { "type": "model", "id": "claude/sonnet" }],
            "has_more": true, "first_id": "claude-opus-4-6", "last_id": "claude/sonnet",
        }),
        "claude%2Fsonnet" => json!({
            "data": [{ "type": "model", "id": "claude-haiku-4-5" }],
            "has_more": false, "first_id": "claude-haiku-4-5", "last_id": "claude-haiku-4-5",
        }),
        cursor => panic!("unexpected cursor {cursor}"),
    })
    .await;
    assert_eq!(ids.unwrap(), ["claude-opus-4-6", "claude/sonnet", "claude-haiku-4-5"]);
    assert_eq!(
        urls,
        [
            "https://custom.example.com/v1/models?limit=2&after_id=",
            "https://custom.example.com/v1/models?limit=2&after_id=claude%2Fsonnet",
        ]
    );
}

#[tokio::test]
async fn follows_after_id_where_anthropic_is_served_with_a_bearer_token() {
    let (ids, urls) = list(bearer(), |request, _| {
        let id = format!("claude-{request}");
        json!({ "data": [{ "id": id }], "has_more": request == 1, "first_id": id, "last_id": id })
    })
    .await;
    assert_eq!(ids.unwrap(), ["claude-1", "claude-2"]);
    assert_eq!(
        urls,
        [
            "https://custom.example.com/v1/models",
            "https://custom.example.com/v1/models?after_id=claude-1",
        ]
    );
}

#[tokio::test]
async fn follows_after_of_openai_and_lists_a_model_once() {
    let (ids, urls) = list(bearer(), |request, _| match request {
        1 => json!({
            "object": "list", "data": [{ "id": "gpt-1" }, { "id": "gpt-2" }], "has_more": true, "last_id": "gpt-2",
        }),
        2 => json!({ "object": "list", "data": [{ "id": "gpt-2" }, { "id": "gpt-3" }], "has_more": true }),
        _ => json!({ "object": "list", "data": [{ "id": "gpt-4" }], "has_more": false }),
    })
    .await;
    assert_eq!(ids.unwrap(), ["gpt-1", "gpt-2", "gpt-3", "gpt-4"]);
    assert_eq!(
        urls,
        [
            "https://custom.example.com/v1/models",
            "https://custom.example.com/v1/models?after=gpt-2",
            "https://custom.example.com/v1/models?after=gpt-3",
        ]
    );
}

#[tokio::test]
async fn follows_the_page_token_of_gemini() {
    let models_fetch = json!({ "enabled": true, "authStyle": "x-goog-api-key" });
    let (ids, urls) = list(models_fetch, |request, _| match request {
        1 => json!({ "models": [{ "name": "models/gemini-1" }], "nextPageToken": "a/b" }),
        _ => json!({ "models": [{ "name": "models/gemini-2" }] }),
    })
    .await;
    assert_eq!(ids.unwrap(), ["gemini-1", "gemini-2"]);
    assert!(urls[1].ends_with("pageToken=a%2Fb"), "{}", urls[1]);
}

#[tokio::test]
async fn an_empty_page_is_the_last() {
    let (ids, urls) = list(bearer(), |request, _| match request {
        1 => json!({ "object": "list", "data": [{ "id": "m-1" }], "has_more": true, "last_id": "m-1" }),
        _ => json!({ "object": "list", "data": [], "has_more": true, "last_id": "m-1" }),
    })
    .await;
    assert_eq!(ids.unwrap(), ["m-1"]);
    assert_eq!(urls.len(), 2);
}

#[tokio::test]
async fn refuses_a_cursor_that_repeats() {
    let (ids, urls) = list(
        bearer(),
        |_, _| json!({ "object": "list", "data": [{ "id": "m-1" }], "has_more": true, "last_id": "m-1" }),
    )
    .await;
    assert!(is_unavailable(&ids));
    assert_eq!(urls.len(), 2);
}

#[tokio::test]
async fn refuses_a_listing_without_an_end() {
    let (ids, urls) = list(bearer(), |request, _| {
        let id = format!("m-{request}");
        json!({ "object": "list", "data": [{ "id": id }], "has_more": true, "last_id": id })
    })
    .await;
    assert!(is_unavailable(&ids));
    assert_eq!(urls.len(), 100);
}
