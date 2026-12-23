//! Integration tests for Claude Code subscription upstream: OAuth/import,
//! quota headers & metrics, terminal sentinels, `/v1/models`, pricing, and the
//! Anthropic Messages data-plane pipeline.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use bytes::Bytes;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse, ResponseBody, WebSocketDialer,
};
use floway_json::{Json, json};
use floway_platform::FileStore;
use floway_upstream_claude_code::auth::import::{
    import_from_callback, import_from_credentials_json, import_from_setup_token_callback,
};
use floway_upstream_claude_code::auth::oauth::{ClaudeCodeOAuthFlowKind, authorize_url};
use floway_upstream_claude_code::{
    AccountHealth, ClaudeCodeUpstream, KIND, TokenKind, assert_claude_code_upstream_record, claude_code_probe_metrics,
    claude_code_quota_metrics, claude_code_rate_limited_until, detect_terminal_sentinel,
    parse_claude_code_quota_headers, pricing_for_public_model, read_claude_code_upstream_state,
};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{AnthropicMessages, MessagesRequest, UpstreamCall};
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_runtime::services::{MutateState, UpstreamHttp, UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::StreamExt as _;
use http::HeaderMap;
use parking_lot::Mutex;
use serde_json::{Value, json as sjson};
use tokio_util::task::TaskTracker;

struct NoImages;

impl floway_images::ImageProcessor for NoImages {
    fn compress_to_webp(
        &self,
        _: Bytes,
        _: Option<floway_images::ImageDimensions>,
    ) -> BoxFuture<'_, anyhow::Result<Bytes>> {
        unreachable!()
    }
}

struct RecordedRequest {
    url: String,
    headers: Vec<(String, String)>,
    body: String,
}

struct ScriptedFetcher {
    responses: Mutex<VecDeque<HttpResponse>>,
    sent: Mutex<Vec<RecordedRequest>>,
}

impl ScriptedFetcher {
    fn new(responses: Vec<HttpResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            sent: Mutex::new(Vec::new()),
        })
    }
}

impl Fetcher for ScriptedFetcher {
    fn fetch(&self, req: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let body = match req.body {
                Some(floway_http::RequestBody::Bytes(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                Some(floway_http::RequestBody::Replayable(body)) => {
                    let bytes = floway_http::read_replayable_body(&*body).await.unwrap_or_default();
                    String::from_utf8_lossy(&bytes).into_owned()
                }
                None => String::new(),
            };
            self.sent.lock().push(RecordedRequest {
                url: req.url,
                headers: req.headers,
                body,
            });
            Ok(self.responses.lock().pop_front().expect("scripted response missing"))
        })
    }
}

struct ScriptedHttp(Arc<ScriptedFetcher>);

impl UpstreamHttp for ScriptedHttp {
    fn fetcher(&self, _: &UpstreamSnapshot) -> Arc<dyn Fetcher> {
        self.0.clone()
    }

    fn web_socket_dialer(&self, _: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer> {
        unreachable!()
    }
}

struct MemRepo {
    now: AtomicI64,
    record: Mutex<UpstreamRecord>,
    metrics: Mutex<Vec<(UpstreamMetricIdentity, f64, i64)>>,
}

impl MemRepo {
    fn new(record: UpstreamRecord, now_ms: i64) -> Arc<Self> {
        Arc::new(Self {
            now: AtomicI64::new(now_ms),
            record: Mutex::new(record),
            metrics: Mutex::new(Vec::new()),
        })
    }
}

impl UpstreamRuntimeRepo for MemRepo {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::Relaxed)
    }

    fn get_by_id(&self, id: &str) -> BoxFuture<'static, anyhow::Result<Option<(UpstreamRecord, i64)>>> {
        let rec = self.record.lock().clone();
        let matched = (rec.id == id).then_some((rec, 1));
        Box::pin(async move { Ok(matched) })
    }

    fn save_state(&self, id: &str, mut mutate: MutateState) -> BoxFuture<'static, anyhow::Result<()>> {
        let mut guard = self.record.lock();
        let res = if guard.id == id {
            match mutate(guard.state.clone(), 1) {
                Ok(next) => {
                    guard.state = next;
                    Ok(())
                }
                Err(err) => Err(err),
            }
        } else {
            Ok(())
        };
        Box::pin(async move { res })
    }

    fn record_metric(
        &self,
        _: &str,
        identity: UpstreamMetricIdentity,
        value: f64,
        timestamp: i64,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        self.metrics.lock().push((identity, value, timestamp));
        Box::pin(async { Ok(()) })
    }
}

fn http_response(status: u16, headers: &[(&str, &str)], body: impl Into<Bytes>) -> HttpResponse {
    let mut map = HeaderMap::new();
    for &(k, v) in headers {
        map.append(
            http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            http::header::HeaderValue::from_str(v).unwrap(),
        );
    }
    let bytes: Bytes = body.into();
    HttpResponse {
        status,
        status_text: String::new(),
        headers: map,
        body: ResponseBody::from_stream(Box::pin(futures_util::stream::once(async move { Ok(bytes) }))),
    }
}

fn sample_record(token_kind: &str, access_expires_at: i64, state_health: &str) -> UpstreamRecord {
    let mut account = sjson!({
        "accountUuid": "11111111-2222-3333-4444-555555555555",
        "tokenKind": token_kind,
        "refreshToken": if token_kind == "oauth" { Value::String("rt-old".into()) } else { Value::Null },
        "state": state_health,
        "stateUpdatedAt": "2026-12-23T00:00:00.000Z",
        "accessToken": {
            "token": "at-cached",
            "expiresAt": access_expires_at,
            "refreshedAt": "2026-12-23T00:00:00.000Z"
        },
        "quotaSnapshot": null,
        "usageProbeSnapshot": null
    });
    if state_health != "active" {
        account["stateMessage"] = Value::String("revoked".into());
    }
    UpstreamRecord {
        id: "up-cc-1".to_owned(),
        name: "Claude Max".to_owned(),
        kind: KIND.to_owned(),
        enabled: true,
        usage_refresh_interval_minutes: 60,
        config: sjson!({
            "accounts": [{
                "email": "user@example.com",
                "accountUuid": "11111111-2222-3333-4444-555555555555",
                "organizationUuid": "org-1",
                "subscriptionType": "max",
                "rateLimitTier": "default_claude_max_20x"
            }]
        }),
        state: sjson!({ "accounts": [account] }),
        sort_order: 0,
        created_at: "2026-12-23T00:00:00.000Z".to_owned(),
        updated_at: "2026-12-23T00:00:00.000Z".to_owned(),
        option_overrides: Default::default(),
        disabled_public_model_ids: Vec::new(),
        proxy_fallback_list: Vec::new(),
        model_prefix: None,
        hue: 64,
    }
}

#[test]
fn authorize_urls_and_pricing_and_sentinels_match_spec() {
    let oauth_url = authorize_url("st-1", "ch-1", ClaudeCodeOAuthFlowKind::OAuth);
    assert!(oauth_url.starts_with("https://claude.ai/oauth/authorize?"));
    assert!(oauth_url.contains("code=true"));
    assert!(oauth_url.contains("org%3Acreate_api_key+user%3Aprofile+user%3Ainference"));

    let setup_url = authorize_url("st-2", "ch-2", ClaudeCodeOAuthFlowKind::SetupToken);
    assert!(setup_url.contains("scope=user%3Ainference"));

    assert!(pricing_for_public_model("claude-opus-5-6").is_some());
    assert!(pricing_for_public_model("claude-sonnet-5-6").is_some());
    assert!(pricing_for_public_model("claude-fable-5-2").is_some());
    assert!(pricing_for_public_model("unknown-model").is_none());

    let s400 = detect_terminal_sentinel(
        400,
        r#"{"error":{"type":"invalid_request_error","message":"This organization has been disabled."}}"#,
    )
    .unwrap();
    assert_eq!(s400.reason, "org_disabled_400_sentinel");

    let s403 = detect_terminal_sentinel(
        403,
        r#"{"error":{"type":"permission_error","message":"OAuth authentication is currently not allowed for this org"}}"#,
    )
    .unwrap();
    assert_eq!(s403.reason, "org_banned_403_sentinel");
}

#[test]
fn parses_quota_headers_rate_limit_and_decimal_metrics() {
    let mut headers = HttpHeaders::new();
    headers.set("anthropic-ratelimit-unified-status", "rejected");
    headers.set("anthropic-ratelimit-unified-5h-status", "rejected");
    headers.set("anthropic-ratelimit-unified-5h-reset", "2000000000");
    headers.set("anthropic-ratelimit-unified-5h-utilization", "0.07");
    headers.set("anthropic-ratelimit-unified-7d-status", "allowed");
    headers.set("anthropic-ratelimit-unified-7d-utilization", "0.25");
    headers.set("anthropic-ratelimit-unified-representative-claim", "five_hour");
    headers.set("anthropic-ratelimit-unified-fallback", "available");

    let snap = parse_claude_code_quota_headers(&headers);
    assert_eq!(snap.status.as_deref(), Some("rejected"));
    assert_eq!(snap.fallback_available, Some(true));
    assert_eq!(snap.five_hour.as_ref().unwrap().utilization, Some(0.07));

    // Exact decimal scaling: 0.07 * 100 === 7.0 (not 7.000000000000001).
    let metrics = claude_code_quota_metrics(&snap);
    assert_eq!(metrics[0].value, 7.0);
    assert_eq!(metrics[1].value, 25.0);

    let probe_body = sjson!({
        "five_hour": { "utilization": 14.5 },
        "seven_day_sonnet": { "utilization": 3.0 }
    });
    assert_eq!(claude_code_probe_metrics(probe_body.as_object().unwrap()).len(), 2);

    let entry = floway_upstream_claude_code::ClaudeCodeQuotaSnapshotEntry {
        fetched_at: 1_900_000_000_000.0,
        model_id: Some("claude-sonnet-4-6".to_owned()),
        data: snap,
    };
    let until = claude_code_rate_limited_until(Some(&entry), 1_900_000_000_000, None);
    assert!(until.is_some());
}

#[tokio::test]
async fn imports_oauth_setup_token_and_credentials_json() {
    let fetcher = ScriptedFetcher::new(vec![
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":3600,"scope":"user:profile user:inference"}"#,
        ),
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"account":{"uuid":"acc-1","email":"a@b.com"},"organization":{"uuid":"org-1","organization_type":"claude_max","rate_limit_tier":"default_claude_max_5x"}}"#,
        ),
    ]);
    let imported = import_from_callback("code-1", "ver-1", "st-1", &*fetcher, || 1_700_000_000_000)
        .await
        .unwrap();
    let state = read_claude_code_upstream_state(&imported.state).unwrap();
    assert_eq!(state.sole().token_kind, TokenKind::OAuth);
    assert_eq!(state.sole().refresh_token.as_deref(), Some("rt-1"));
    assert_eq!(state.sole().state, AccountHealth::Active);

    // Setup token lacks user:profile -> 403 permission_error degrades identity gracefully.
    let setup_fetcher = ScriptedFetcher::new(vec![
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"access_token":"st-tok","expires_in":31536000,"scope":"user:inference"}"#,
        ),
        http_response(
            403,
            &[("content-type", "application/json")],
            r#"{"error":{"type":"permission_error","message":"missing user:profile"}}"#,
        ),
    ]);
    let setup = import_from_setup_token_callback("c", "v", "s", &*setup_fetcher, || 1_700_000_000_000)
        .await
        .unwrap();
    let setup_state = read_claude_code_upstream_state(&setup.state).unwrap();
    assert_eq!(setup_state.sole().token_kind, TokenKind::SetupToken);
    assert!(setup_state.sole().refresh_token.is_none());
    assert!(setup.config["accounts"][0]["email"].is_null());

    // credentials.json rejects seconds-encoded expiresAt.
    let err = import_from_credentials_json(
        r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r","expiresAt":1700000000}}"#,
        &*setup_fetcher,
        || 1_700_000_000_000,
    )
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("seconds"));
}

#[tokio::test]
async fn lists_models_and_serves_messages_with_mimicry_and_401_retry() {
    let now_ms = 1_700_000_000_000i64;
    let record = sample_record("oauth", now_ms + 3_600_000, "active");
    assert_claude_code_upstream_record(&record).unwrap();

    let upstream = ClaudeCodeUpstream::default();
    let repo = MemRepo::new(record.clone(), now_ms);

    // 1. /v1/models fetch
    let models_fetcher = ScriptedFetcher::new(vec![http_response(
        200,
        &[("content-type", "application/json")],
        r#"{"data":[{"id":"claude-sonnet-4-5-20250929","display_name":"Claude Sonnet 4.5","max_input_tokens":200000,"capabilities":{"image_input":{"supported":true},"thinking":{"types":{"enabled":{"supported":true},"adaptive":{"supported":true},"disabled":{"supported":true}}},"effort":{"supported":true,"low":{"supported":true},"medium":{"supported":true},"high":{"supported":true}}}}]}"#,
    )]);
    let models = upstream
        .get_models(
            &record,
            &[],
            UpstreamAccess {
                fetcher: models_fetcher.clone(),
                repo: repo.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "claude-sonnet-4-5");
    assert_eq!(models[0].upstream_model_id, "claude-sonnet-4-5-20250929");
    assert!(models[0].pricing.is_some());
    assert!(
        models[0]
            .generation
            .as_ref()
            .unwrap()
            .reasoning
            .as_ref()
            .unwrap()
            .can_disable
            == Some(true)
    );

    // 2. Data-plane non-CC call -> gets 401 on cached token -> refreshes -> retries -> succeeds + captures quota!
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5-20250929\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let dp_fetcher = ScriptedFetcher::new(vec![
        http_response(
            401,
            &[("content-type", "application/json")],
            r#"{"type":"error","error":{"type":"authentication_error","message":"expired"}}"#,
        ),
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"access_token":"at-fresh","refresh_token":"rt-new","expires_in":3600,"scope":"user:inference"}"#,
        ),
        http_response(
            200,
            &[
                ("content-type", "text/event-stream"),
                ("anthropic-ratelimit-unified-status", "allowed"),
                ("anthropic-ratelimit-unified-5h-utilization", "0.12"),
            ],
            sse,
        ),
    ]);

    let tmp = tempfile::tempdir().unwrap();
    let tracker = TaskTracker::new();
    let services = UpstreamServices {
        http: Arc::new(ScriptedHttp(dp_fetcher.clone())),
        capture: None,
        repo: repo.clone(),
        files: Arc::new(FileStore::open(tmp.path()).unwrap()),
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: tracker.clone(),
    };

    let handler = upstream.pipelines().anthropic_messages.as_ref().unwrap();
    let call = UpstreamCall::<AnthropicMessages> {
        upstream: Arc::new(UpstreamSnapshot::new(&record, 1)),
        model: Arc::new(UpstreamModel {
            options: upstream.default_options(),
            ..models[0].clone()
        }),
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: json!({
                "system": "Speak French.",
                "messages": json!([json!({ "role": "user", "content": "Hello world from test client" })]),
            }),
            anthropic_beta: vec![],
        },
        services,
    };

    let answer = handler(call).await;
    let ok = answer.outcome.unwrap();
    let events: Vec<Json> = ok.body.map(|r| r.unwrap()).collect().await;
    assert_eq!(events.len(), 2);

    tracker.close();
    tracker.wait().await;

    let sent = dp_fetcher.sent.lock();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].url, "https://api.anthropic.com/v1/messages?beta=true");
    assert_eq!(sent[1].url, "https://platform.claude.com/v1/oauth/token");
    assert_eq!(sent[2].url, "https://api.anthropic.com/v1/messages?beta=true");
    // Reshaped request includes oauth-2025-04-20 beta and Bearer at-fresh on retry.
    assert!(
        sent[2]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("anthropic-beta") && v.contains("oauth-2025-04-20"))
    );
    assert!(
        sent[2]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer at-fresh")
    );
    let body: Value = serde_json::from_str(&sent[2].body).unwrap();
    assert_eq!(body["stream"], Value::Bool(true));
    assert_eq!(body["system"].as_array().unwrap().len(), 3);

    // Rotated refresh token and captured quota snapshot were persisted.
    let updated_state = read_claude_code_upstream_state(&repo.record.lock().state).unwrap();
    assert_eq!(updated_state.sole().refresh_token.as_deref(), Some("rt-new"));
    assert_eq!(
        updated_state
            .sole()
            .quota_snapshot
            .as_ref()
            .unwrap()
            .data
            .status
            .as_deref(),
        Some("allowed")
    );
    assert_eq!(repo.metrics.lock().len(), 1);
    assert_eq!(repo.metrics.lock()[0].1, 12.0);
}

#[tokio::test]
async fn rejects_inactive_account_with_503() {
    let now_ms = 1_700_000_000_000i64;
    let record = sample_record("oauth", now_ms + 3_600_000, "refresh_failed");
    let upstream = ClaudeCodeUpstream::default();
    let repo = MemRepo::new(record.clone(), now_ms);
    let tmp = tempfile::tempdir().unwrap();
    let services = UpstreamServices {
        http: Arc::new(ScriptedHttp(ScriptedFetcher::new(vec![]))),
        capture: None,
        repo,
        files: Arc::new(FileStore::open(tmp.path()).unwrap()),
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: TaskTracker::new(),
    };
    let handler = upstream.pipelines().anthropic_messages.as_ref().unwrap();
    let call = UpstreamCall::<AnthropicMessages> {
        upstream: Arc::new(UpstreamSnapshot::new(&record, 1)),
        model: Arc::new(UpstreamModel::listed("claude-sonnet-4-6")),
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: json!({ "messages": json!([]) }),
            anthropic_beta: vec![],
        },
        services,
    };
    let answer = handler(call).await;
    match answer.outcome {
        Err(OperationError::Protocol { head, error }) => {
            assert_eq!(head.status, 503);
            assert_eq!(
                error.get("error").unwrap().get("type").and_then(Json::as_str),
                Some("claude_code_upstream_unavailable")
            );
        }
        Err(other) => panic!("expected 503 protocol error, got {other:?}"),
        Ok(_) => panic!("expected 503 protocol error, got Ok"),
    }
}
