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
    import_from_callback, import_from_credentials_json, import_from_raw_setup_token, import_from_session_key,
    import_from_setup_token_callback,
};
use floway_upstream_claude_code::auth::oauth::{ClaudeCodeOAuthFlowKind, authorize_url};
use floway_upstream_claude_code::{
    AccountHealth, ClaudeCodeUpstream, Holder, KIND, TokenKind, assert_claude_code_upstream_record,
    claude_code_probe_metrics, claude_code_quota_metrics, claude_code_rate_limited_until, detect_terminal_sentinel,
    is_fast_mode_entitlement_error, parse_claude_code_quota_headers, pricing_for_public_model,
    read_claude_code_upstream_state,
};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{AnthropicMessages, AnthropicMessagesCountTokens, MessagesRequest, UpstreamCall};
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

#[tokio::test]
async fn real_cc_passthrough_adds_oauth_beta_filters_betas_and_rebinds_user_id() {
    let now_ms = 1_700_000_000_000i64;
    let record = sample_record("oauth", now_ms + 3_600_000, "active");
    let upstream = ClaudeCodeUpstream::default();
    let repo = MemRepo::new(record.clone(), now_ms);
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-6\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let fetcher = ScriptedFetcher::new(vec![http_response(200, &[("content-type", "text/event-stream")], sse)]);

    let tmp = tempfile::tempdir().unwrap();
    let services = UpstreamServices {
        http: Arc::new(ScriptedHttp(fetcher.clone())),
        capture: None,
        repo,
        files: Arc::new(FileStore::open(tmp.path()).unwrap()),
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: TaskTracker::new(),
    };

    let mut inbound_headers = HttpHeaders::new();
    inbound_headers.set("user-agent", "claude-cli/2.1.333 (external, cli)");
    inbound_headers.set("x-app", "cli");
    inbound_headers.set("anthropic-version", "2023-06-01");
    inbound_headers.set("x-claude-code-session-id", "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");

    let caller_user_id = sjson!({
        "device_id": "0".repeat(64),
        "account_uuid": "caller-foreign-account",
        "session_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
    })
    .to_string();

    let handler = upstream.pipelines().anthropic_messages.as_ref().unwrap();
    let call = UpstreamCall::<AnthropicMessages> {
        upstream: Arc::new(UpstreamSnapshot::new(&record, 1)),
        model: Arc::new(UpstreamModel {
            options: upstream.default_options(),
            ..UpstreamModel::listed("claude-sonnet-4-6")
        }),
        headers: Arc::new(inbound_headers),
        request: MessagesRequest {
            payload: json!({
                "system": json!([json!({ "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." })]),
                "metadata": json!({ "user_id": caller_user_id }),
                "messages": json!([json!({ "role": "user", "content": "hi" })]),
            }),
            // Real CC client using API-key mode does NOT send oauth-2025-04-20,
            // and may send newly released official betas that must be preserved.
            anthropic_beta: vec![
                "claude-code-20250219".to_owned(),
                "future-official-beta-2027-01-01".to_owned(),
            ],
        },
        services,
    };

    let answer = handler(call).await;
    let events: Vec<Json> = answer.outcome.unwrap().body.map(|r| r.unwrap()).collect().await;
    assert_eq!(events.len(), 2);

    let sent = fetcher.sent.lock();
    assert_eq!(sent.len(), 1);
    let beta = sent[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert!(
        beta.contains("oauth-2025-04-20"),
        "must inject oauth beta on real CC passthrough: {beta}"
    );
    assert!(beta.contains("claude-code-20250219"));
    assert!(
        beta.contains("future-official-beta-2027-01-01"),
        "real CC passthrough must preserve new official beta flags: {beta}"
    );

    let body: Value = serde_json::from_str(&sent[0].body).unwrap();
    let uid: Value = serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
    assert_eq!(uid["account_uuid"], "11111111-2222-3333-4444-555555555555");
    assert_ne!(uid["device_id"], "0".repeat(64));
    assert_ne!(uid["session_id"], "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    let sent_sid = sent[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-claude-code-session-id"))
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert_eq!(sent_sid, uid["session_id"].as_str().unwrap());
}

#[tokio::test]
async fn serves_count_tokens_strips_disallowed_fields_and_adds_betas() {
    let now_ms = 1_700_000_000_000i64;
    let record = sample_record("oauth", now_ms + 3_600_000, "active");
    let upstream = ClaudeCodeUpstream::default();
    let repo = MemRepo::new(record.clone(), now_ms);
    let fetcher = ScriptedFetcher::new(vec![http_response(
        200,
        &[("content-type", "application/json")],
        r#"{"input_tokens":123}"#,
    )]);

    let tmp = tempfile::tempdir().unwrap();
    let services = UpstreamServices {
        http: Arc::new(ScriptedHttp(fetcher.clone())),
        capture: None,
        repo,
        files: Arc::new(FileStore::open(tmp.path()).unwrap()),
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: TaskTracker::new(),
    };

    let handler = upstream
        .pipelines()
        .anthropic_messages_count_tokens
        .as_ref()
        .expect("claude-code must implement count_tokens");
    let call = UpstreamCall::<AnthropicMessagesCountTokens> {
        upstream: Arc::new(UpstreamSnapshot::new(&record, 1)),
        model: Arc::new(UpstreamModel {
            options: upstream.default_options(),
            ..UpstreamModel::listed("claude-sonnet-4-6")
        }),
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: json!({
                "stream": true,
                "max_tokens": 1024.0,
                "temperature": 0.5,
                "metadata": json!({ "user_id": "abc" }),
                "context_management": json!({}),
                "messages": json!([json!({ "role": "user", "content": "count me" })]),
            }),
            anthropic_beta: vec![],
        },
        services,
    };

    let ans = handler(call).await;
    assert_eq!(
        ans.outcome.unwrap().body.get("input_tokens").and_then(Json::as_f64),
        Some(123.0)
    );

    let sent = fetcher.sent.lock();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].url,
        "https://api.anthropic.com/v1/messages/count_tokens?beta=true"
    );
    assert!(
        !sent[0]
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-stainless-timeout"))
    );
    let beta = sent[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert!(beta.contains("oauth-2025-04-20"));
    assert!(beta.contains("token-counting-2024-11-01"));

    let body: Value = serde_json::from_str(&sent[0].body).unwrap();
    assert!(body.get("metadata").is_none());
    assert!(body.get("context_management").is_none());
    assert!(body.get("stream").is_none());
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("temperature").is_none());
}

#[tokio::test]
async fn cloaks_non_cc_tools_signs_cch_and_restores_streamed_tool_names() {
    let now_ms = 1_700_000_000_000i64;
    let record = sample_record("oauth", now_ms + 3_600_000, "active");
    let upstream = ClaudeCodeUpstream::default();
    let repo = MemRepo::new(record.clone(), now_ms);
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-6\"}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"cc_sess_list\",\"input\":{}}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    let fetcher = ScriptedFetcher::new(vec![http_response(200, &[("content-type", "text/event-stream")], sse)]);

    let tmp = tempfile::tempdir().unwrap();
    let services = UpstreamServices {
        http: Arc::new(ScriptedHttp(fetcher.clone())),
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
        model: Arc::new(UpstreamModel {
            options: upstream.default_options(),
            ..UpstreamModel::listed("claude-sonnet-4-6")
        }),
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: json!({
                "tools": json!([
                    json!({ "name": "sessions_list", "input_schema": json!({}) }),
                ]),
                "tool_choice": json!({ "type": "tool", "name": "sessions_list" }),
                "messages": json!([json!({ "role": "user", "content": "list my sessions please" })]),
            }),
            anthropic_beta: vec![],
        },
        services,
    };

    let answer = handler(call).await;
    let events: Vec<Json> = answer.outcome.unwrap().body.map(|r| r.unwrap()).collect().await;
    assert_eq!(events.len(), 3);
    assert_eq!(
        events[1]
            .get("content_block")
            .and_then(|b| b.get("name"))
            .and_then(Json::as_str),
        Some("sessions_list")
    );

    let sent = fetcher.sent.lock();
    let body: Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(body["tools"][0]["name"], "cc_sess_list");
    assert_eq!(body["tool_choice"]["name"], "cc_sess_list");
    // CCH placeholder must be replaced with a real xxHash64 digest.
    let billing = body["system"][0]["text"].as_str().unwrap();
    assert!(billing.contains("cch="));
    assert!(!billing.contains("cch=00000;"));
}

#[tokio::test]
async fn cooldowns_529_headerless_429_and_scopes_7d_oi_to_fable() {
    // 1. 7d_oi quota window only rate-limits Fable models, not Sonnet.
    let mut headers = HttpHeaders::new();
    headers.set("anthropic-ratelimit-unified-status", "rejected");
    headers.set("anthropic-ratelimit-unified-representative-claim", "seven_day_oi");
    headers.set("anthropic-ratelimit-unified-7d_oi-status", "rejected");
    headers.set("anthropic-ratelimit-unified-7d_oi-reset", "2000000000");
    headers.set("anthropic-ratelimit-unified-7d_oi-surpassed-threshold", "true");
    let snap = parse_claude_code_quota_headers(&headers);
    let entry = floway_upstream_claude_code::ClaudeCodeQuotaSnapshotEntry {
        fetched_at: 1_900_000_000_000.0,
        model_id: Some("claude-fable-5-2".to_owned()),
        data: snap,
    };
    assert!(claude_code_rate_limited_until(Some(&entry), 1_900_000_000_000, Some("claude-fable-5-2")).is_some());
    assert!(claude_code_rate_limited_until(Some(&entry), 1_900_000_000_000, Some("claude-sonnet-4-6")).is_none());

    // 2. Fast-mode entitlement error classifier & expanded terminal sentinels.
    assert!(is_fast_mode_entitlement_error(
        429,
        r#"{"error":{"type":"rate_limit_error","message":"Fast mode requires extra usage credits"}}"#
    ));
    assert_eq!(
        detect_terminal_sentinel(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#
        )
        .unwrap()
        .reason,
        "credit_balance_exhausted_400_sentinel"
    );

    // 3. 529 overloaded triggers in-memory cooldown for subsequent request.
    let now_ms = 1_700_000_000_000i64;
    let record = sample_record("oauth", now_ms + 3_600_000, "active");
    let upstream = ClaudeCodeUpstream::default();
    let repo = MemRepo::new(record.clone(), now_ms);
    let fetcher = ScriptedFetcher::new(vec![http_response(
        529,
        &[("content-type", "application/json"), ("retry-after", "45")],
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
    )]);
    let tmp = tempfile::tempdir().unwrap();
    let make_services = || UpstreamServices {
        http: Arc::new(ScriptedHttp(fetcher.clone())),
        capture: None,
        repo: repo.clone(),
        files: Arc::new(FileStore::open(tmp.path()).unwrap()),
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: TaskTracker::new(),
    };
    let handler = upstream.pipelines().anthropic_messages.as_ref().unwrap();
    let make_call = || UpstreamCall::<AnthropicMessages> {
        upstream: Arc::new(UpstreamSnapshot::new(&record, 1)),
        model: Arc::new(UpstreamModel {
            options: upstream.default_options(),
            ..UpstreamModel::listed("claude-sonnet-4-6")
        }),
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: json!({ "messages": json!([json!({ "role": "user", "content": "hi" })]) }),
            anthropic_beta: vec![],
        },
        services: make_services(),
    };

    let first = handler(make_call()).await;
    assert!(matches!(first.outcome, Err(OperationError::Protocol { head, .. }) if head.status == 529));
    // Second call short-circuits locally with 529 without dialing upstream again.
    let second = handler(make_call()).await;
    assert!(matches!(second.outcome, Err(OperationError::Protocol { head, .. }) if head.status == 529));
    assert_eq!(fetcher.sent.lock().len(), 1);
}

#[tokio::test]
async fn imports_raw_setup_token_session_key_code_hash_state_and_retains_refresh_token() {
    // 1. code#state splitting in callback exchange.
    let cb_fetcher = ScriptedFetcher::new(vec![
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"access_token":"at-frag","refresh_token":"rt-frag","expires_in":3600,"scope":"user:inference"}"#,
        ),
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"account":{"uuid":"acc-frag","email":"frag@example.com"}}"#,
        ),
    ]);
    let _ = import_from_callback("realcode#fragstate", "ver", "fallback", &*cb_fetcher, || {
        1_700_000_000_000
    })
    .await
    .unwrap();
    let req_body: Value = serde_json::from_str(&cb_fetcher.sent.lock()[0].body).unwrap();
    assert_eq!(req_body["code"], "realcode");
    assert_eq!(req_body["state"], "fragstate");

    // 2. Direct raw setup-token paste.
    let raw_fetcher = ScriptedFetcher::new(vec![http_response(
        403,
        &[("content-type", "application/json")],
        r#"{"error":{"type":"permission_error","message":"missing user:profile"}}"#,
    )]);
    let raw = import_from_raw_setup_token("sk-ant-oat01-demo-token", &*raw_fetcher, || 1_700_000_000_000)
        .await
        .unwrap();
    let raw_state = read_claude_code_upstream_state(&raw.state).unwrap();
    assert_eq!(raw_state.sole().token_kind, TokenKind::SetupToken);
    assert_eq!(
        raw_state.sole().access_token.as_ref().unwrap().token,
        "sk-ant-oat01-demo-token"
    );

    // 3. Automated sessionKey cookie OAuth login.
    let cookie_fetcher = ScriptedFetcher::new(vec![
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"[{"uuid":"org-personal"},{"uuid":"org-team","raven_type":"team"}]"#,
        ),
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"redirect_uri":"https://platform.claude.com/oauth/code/callback?code=ck-code&state=ck-state"}"#,
        ),
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"access_token":"at-ck","refresh_token":"rt-ck","expires_in":3600,"scope":"user:inference user:profile"}"#,
        ),
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"account":{"uuid":"acc-ck","email":"ck@example.com"},"organization":{"uuid":"org-team","organization_type":"claude_team"}}"#,
        ),
    ]);
    let ck = import_from_session_key(
        "sk-ant-sid01-test",
        ClaudeCodeOAuthFlowKind::OAuth,
        &*cookie_fetcher,
        || 1_700_000_000_000,
    )
    .await
    .unwrap();
    let ck_state = read_claude_code_upstream_state(&ck.state).unwrap();
    assert_eq!(ck_state.sole().refresh_token.as_deref(), Some("rt-ck"));
    assert!(cookie_fetcher.sent.lock()[1].url.contains("org-team/authorize"));

    // 4. Refresh omits refresh_token -> retains old refresh_token + 429 cooldown blocks retry storm.
    let now_ms = 1_700_000_000_000i64;
    let record = sample_record("oauth", now_ms - 1_000, "active");
    let repo = MemRepo::new(record.clone(), now_ms);
    let upstream = ClaudeCodeUpstream::default();
    let refresh_fetcher = ScriptedFetcher::new(vec![
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"access_token":"at-no-rt","expires_in":3600,"scope":"user:inference"}"#,
        ),
        http_response(
            429,
            &[("content-type", "application/json"), ("retry-after", "25")],
            r#"{"error":"rate_limited","error_description":"slow down"}"#,
        ),
    ]);
    let holder = Holder {
        upstream_id: record.id.clone(),
        repo: repo.clone(),
        fetcher: refresh_fetcher.clone(),
    };
    let lease = upstream.tokens().acquire(holder.clone(), true, None).await.unwrap();
    assert_eq!(lease.entry.token, "at-no-rt");
    // Refresh request must omit `scope` so existing 3-scope tokens don't hit invalid_scope.
    let refresh_body: Value = serde_json::from_str(&refresh_fetcher.sent.lock()[0].body).unwrap();
    assert!(refresh_body.get("scope").is_none());
    let after = read_claude_code_upstream_state(&repo.record.lock().state).unwrap();
    assert_eq!(after.sole().refresh_token.as_deref(), Some("rt-old"));

    // Trigger 429 on forced refresh -> second forced refresh short-circuits locally.
    assert!(upstream.tokens().acquire(holder.clone(), true, None).await.is_err());
    assert!(upstream.tokens().acquire(holder, true, None).await.is_err());
    assert_eq!(refresh_fetcher.sent.lock().len(), 2);
}
