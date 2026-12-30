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
use floway_upstream_runtime::client_profiles::claude_code::compute_billing_cch_hex_from_zeroed_json;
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

    fn disable(&self, _: &str, _: i64) -> BoxFuture<'static, anyhow::Result<bool>> {
        unreachable!()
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

fn header_names(headers: &[(String, String)]) -> Vec<String> {
    headers.iter().map(|(name, _)| name.to_ascii_lowercase()).collect()
}

fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// Every name of `expected` is present, in that relative order.
fn assert_in_order(names: &[String], expected: &[&str]) {
    let mut last = None;
    for name in expected {
        let at = names
            .iter()
            .position(|candidate| candidate == name)
            .unwrap_or_else(|| panic!("header {name} missing from {names:?}"));
        assert!(
            last.is_none_or(|previous| previous < at),
            "{name} out of order in {names:?}"
        );
        last = Some(at);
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
    assert!(oauth_url.starts_with("https://claude.com/cai/oauth/authorize?"));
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
    // Claude 4 rejects a `role=system` turn: the caller's system text rides in
    // the first user turn as a reminder, with no synthetic acknowledgement.
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        body["messages"][0]["content"][0]["text"],
        "<system-reminder>\nSpeak French.\n</system-reminder>"
    );
    // The 401 retry replays the very same request: nothing advanced in between.
    assert_eq!(sent[0].body, sent[2].body);

    // Final wire order after `set_secret` filled the reserved slot: Accept,
    // Authorization, Content-Type, User-Agent, session id, Stainless set,
    // anthropic-beta, browser-access, version, x-app, x-claude…, request id.
    let raw: Vec<&str> = sent[2].headers.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(&raw[..4], ["Accept", "Authorization", "Content-Type", "User-Agent"]);
    assert_in_order(
        &header_names(&sent[2].headers),
        &[
            "accept",
            "authorization",
            "content-type",
            "user-agent",
            "x-claude-code-session-id",
            "x-stainless-arch",
            "x-stainless-timeout",
            "anthropic-beta",
            "anthropic-dangerous-direct-browser-access",
            "anthropic-version",
            "x-app",
            "x-claude-1p-request-class",
            "x-claude-code-request-class",
            "x-claude-code-prompt-id",
            "x-claude-code-sandy-plover",
            "x-client-request-id",
        ],
    );
    assert_eq!(sent[2].headers[1].1, "Bearer at-fresh");
    assert_eq!(
        header_value(&sent[2].headers, "user-agent").unwrap(),
        "claude-cli/2.1.358 (external, cli)"
    );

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
    let names = header_names(&sent[0].headers);
    assert_in_order(
        &names,
        &[
            "accept",
            "authorization",
            "content-type",
            "user-agent",
            "anthropic-beta",
            "anthropic-version",
            "x-app",
        ],
    );
    // A count request carries no conversation identity.
    assert!(!names.iter().any(|name| name == "x-claude-code-prompt-id"));
    assert_eq!(
        header_value(&sent[0].headers, "authorization").unwrap(),
        "Bearer at-cached"
    );

    let body: Value = serde_json::from_str(&sent[0].body).unwrap();
    assert!(body.get("metadata").is_none());
    assert!(body.get("diagnostics").is_none());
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

/// One upstream instance plus a scripted wire, for tests that send several
/// requests through the same runtime caches.
struct Rig {
    upstream: ClaudeCodeUpstream,
    record: UpstreamRecord,
    repo: Arc<MemRepo>,
    fetcher: Arc<ScriptedFetcher>,
    files: tempfile::TempDir,
}

impl Rig {
    fn new(responses: Vec<HttpResponse>) -> Self {
        let now_ms = 1_700_000_000_000i64;
        let record = sample_record("oauth", now_ms + 3_600_000, "active");
        Self {
            upstream: ClaudeCodeUpstream::default(),
            repo: MemRepo::new(record.clone(), now_ms),
            record,
            fetcher: ScriptedFetcher::new(responses),
            files: tempfile::tempdir().unwrap(),
        }
    }

    async fn messages(
        &self,
        model_id: &str,
        headers: HttpHeaders,
        payload: Json,
        anthropic_beta: Vec<String>,
    ) -> Result<Vec<Json>, OperationError> {
        let services = UpstreamServices {
            http: Arc::new(ScriptedHttp(self.fetcher.clone())),
            capture: None,
            repo: self.repo.clone(),
            files: Arc::new(FileStore::open(self.files.path()).unwrap()),
            images: Arc::new(NoImages),
            web_sockets: None,
            graceful_interrupt: None,
            responses_session: None,
            background: TaskTracker::new(),
        };
        let handler = self.upstream.pipelines().anthropic_messages.as_ref().unwrap().clone();
        let answer = handler(UpstreamCall::<AnthropicMessages> {
            upstream: Arc::new(UpstreamSnapshot::new(&self.record, 1)),
            model: Arc::new(UpstreamModel {
                options: self.upstream.default_options(),
                ..UpstreamModel::listed(model_id)
            }),
            headers: Arc::new(headers),
            request: MessagesRequest {
                payload,
                anthropic_beta,
            },
            services,
        })
        .await;
        let ok = answer.outcome?;
        Ok(ok.body.map(|event| event.unwrap()).collect().await)
    }

    /// The `n`th request that reached the wire, as JSON.
    fn body(&self, n: usize) -> Value {
        serde_json::from_str(&self.fetcher.sent.lock()[n].body).unwrap()
    }

    fn header(&self, n: usize, name: &str) -> Option<String> {
        header_value(&self.fetcher.sent.lock()[n].headers, name)
    }
}

fn completed(message_id: &str, request_id: &str) -> HttpResponse {
    let sse = format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"{message_id}\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-opus-5-6\"}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    );
    http_response(
        200,
        &[("content-type", "text/event-stream"), ("request-id", request_id)],
        sse,
    )
}

/// The value of one `key=value;` tag of the billing attribution block.
fn billing_tag(body: &Value, key: &str) -> Option<String> {
    let text = body["system"][0]["text"].as_str()?;
    let marker = format!(" {key}=");
    let start = text.find(&marker)? + marker.len();
    let end = text[start..].find(';')? + start;
    Some(text[start..end].to_owned())
}

fn tool_round_trip(first_prompt: &str) -> Json {
    json!({
        "messages": json!([
            json!({ "role": "user", "content": first_prompt }),
            json!({ "role": "assistant", "content": json!([
                json!({ "type": "text", "text": "reading" }),
                json!({ "type": "tool_use", "id": "toolu_1", "name": "Read", "input": json!({}) }),
            ]) }),
            json!({ "role": "user", "content": json!([
                json!({ "type": "tool_result", "tool_use_id": "toolu_1", "content": "done" }),
            ]) }),
        ])
    })
}

#[tokio::test]
async fn continuity_chains_message_and_request_ids_across_tool_round_trips_and_new_prompts() {
    let rig = Rig::new(vec![
        completed("msg_c1", "req_011CAAAA1"),
        completed("msg_c2", "req_011CAAAA2"),
        completed("msg_c3", "req_011CAAAA3"),
    ]);
    let first = json!({ "messages": json!([json!({ "role": "user", "content": "Hello continuity" })]) });
    rig.messages("claude-opus-5-6", HttpHeaders::new(), first, vec![])
        .await
        .unwrap();
    rig.messages(
        "claude-opus-5-6",
        HttpHeaders::new(),
        tool_round_trip("Hello continuity"),
        vec![],
    )
    .await
    .unwrap();
    let new_prompt = json!({
        "messages": json!([
            json!({ "role": "user", "content": "Hello continuity" }),
            json!({ "role": "assistant", "content": "hi" }),
            json!({ "role": "user", "content": "Something else entirely" }),
        ])
    });
    rig.messages("claude-opus-5-6", HttpHeaders::new(), new_prompt, vec![])
        .await
        .unwrap();

    let (one, two, three) = (rig.body(0), rig.body(1), rig.body(2));

    // First request: no predecessor, first prompt, first turn.
    assert_eq!(one["diagnostics"]["previous_message_id"], Value::Null);
    assert!(billing_tag(&one, "cc_prev_req").is_none());
    assert_eq!(billing_tag(&one, "cc_turn_origin").as_deref(), Some("human"));
    assert_eq!(billing_tag(&one, "cc_prompt_index").as_deref(), Some("0"));
    assert_eq!(billing_tag(&one, "cc_turn_index").as_deref(), Some("1"));
    let prompt_id = billing_tag(&one, "cc_prompt_id").unwrap();
    assert_eq!(
        rig.header(0, "x-claude-code-prompt-id").as_deref(),
        Some(prompt_id.as_str())
    );

    // Tool round trip: same prompt, next turn, chained to the first response.
    assert_eq!(billing_tag(&two, "cc_prompt_id").as_deref(), Some(prompt_id.as_str()));
    assert_eq!(
        rig.header(1, "x-claude-code-prompt-id").as_deref(),
        Some(prompt_id.as_str())
    );
    assert_eq!(billing_tag(&two, "cc_prompt_index").as_deref(), Some("0"));
    assert_eq!(billing_tag(&two, "cc_turn_index").as_deref(), Some("2"));
    // A mimicked request is not chained to the previous response.
    assert!(billing_tag(&two, "cc_prev_req").is_none());
    assert_eq!(two["diagnostics"]["previous_message_id"], Value::Null);
    assert_eq!(
        rig.header(1, "x-claude-code-sandy-plover").as_deref(),
        Some(r#"["Read"]"#)
    );

    // A new human prompt: new id, next prompt index, first turn, chained again.
    let new_id = billing_tag(&three, "cc_prompt_id").unwrap();
    assert_ne!(new_id, prompt_id);
    assert_eq!(
        rig.header(2, "x-claude-code-prompt-id").as_deref(),
        Some(new_id.as_str())
    );
    assert_eq!(billing_tag(&three, "cc_prompt_index").as_deref(), Some("0"));
    assert_eq!(billing_tag(&three, "cc_turn_index").as_deref(), Some("1"));
    assert!(billing_tag(&three, "cc_prev_req").is_none());
    assert_eq!(three["diagnostics"]["previous_message_id"], Value::Null);

    // CCH is signed last, over the finished tags.
    assert!(!three["system"][0]["text"].as_str().unwrap().contains("cch=00000;"));
}

fn genuine_request(session: &str, content: Json) -> (HttpHeaders, Json) {
    let mut headers = HttpHeaders::new();
    headers.set("accept", "application/json");
    headers.set("user-agent", "claude-cli/2.1.358 (external, cli)");
    headers.set("x-app", "cli");
    headers.set("anthropic-beta", "claude-code-20250219,oauth-2025-04-20");
    headers.set("anthropic-version", "2023-06-01");
    headers.set("x-claude-code-session-id", session);
    let user_id = sjson!({ "device_id": "0".repeat(64), "account_uuid": "x", "session_id": session }).to_string();
    let payload = json!({
        "system": json!([
            json!({ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.358.5fd; cc_entrypoint=cli; cch=00000;" }),
            json!({ "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." }),
        ]),
        "metadata": json!({ "user_id": user_id }),
        "messages": json!([json!({ "role": "user", "content": content })]),
    });
    (headers, payload)
}

#[tokio::test]
async fn a_genuine_client_is_chained_to_the_previous_request_id_across_prompts() {
    let rig = Rig::new(vec![
        completed("msg_n1", "req_011CNAT01"),
        completed("msg_n2", "req_011CNAT02"),
    ]);
    let session = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    for text in ["first question", "second question"] {
        let (headers, payload) = genuine_request(session, text.into());
        rig.messages(
            "claude-sonnet-4-6",
            headers,
            payload,
            vec!["claude-code-20250219".to_owned(), "oauth-2025-04-20".to_owned()],
        )
        .await
        .unwrap();
    }
    let (one, two) = (rig.body(0), rig.body(1));
    assert!(billing_tag(&one, "cc_prev_req").is_none());
    assert_eq!(billing_tag(&two, "cc_prev_req").as_deref(), Some("req_011CNAT01"));
    assert_eq!(billing_tag(&two, "cc_prompt_index").as_deref(), Some("1"));
    assert_eq!(billing_tag(&two, "cc_turn_index").as_deref(), Some("1"));
    assert_ne!(billing_tag(&one, "cc_prompt_id"), billing_tag(&two, "cc_prompt_id"));
    assert_eq!(
        rig.header(1, "x-claude-code-prompt-id"),
        billing_tag(&two, "cc_prompt_id")
    );
}

#[tokio::test]
async fn a_pasted_billing_header_in_a_message_is_left_alone_and_the_real_one_is_signed() {
    let rig = Rig::new(vec![completed("msg_p1", "req_011CFFFFF1")]);
    let pasted = "x-anthropic-billing-header: cc_version=2.1.1.abc; cc_entrypoint=cli; cch=00000;";
    let payload = json!({ "messages": json!([json!({ "role": "user", "content": pasted })]) });
    rig.messages("claude-opus-5-6", HttpHeaders::new(), payload, vec![])
        .await
        .unwrap();

    let body = rig.body(0);
    assert_eq!(body["messages"][0]["content"], pasted);
    let digits = billing_tag(&body, "cch").unwrap();
    assert_eq!(digits.len(), 5);
    assert_ne!(digits, "00000");
}

#[tokio::test]
async fn a_401_framed_as_an_event_stream_still_refreshes_the_token_and_retries() {
    let rig = Rig::new(vec![
        http_response(
            401,
            &[("content-type", "text/event-stream")],
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"expired\"}}\n\n",
        ),
        http_response(
            200,
            &[("content-type", "application/json")],
            r#"{"access_token":"at-fresh","refresh_token":"rt-new","expires_in":3600,"scope":"user:inference"}"#,
        ),
        completed("msg_e1", "req_011CGGGGG1"),
    ]);
    let payload = json!({ "messages": json!([json!({ "role": "user", "content": "retry after sse 401" })]) });
    let events = rig
        .messages("claude-opus-5-6", HttpHeaders::new(), payload, vec![])
        .await
        .expect("the 401 is classified, refreshed and retried");
    assert_eq!(events.len(), 2);
    let sent = rig.fetcher.sent.lock();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].url, "https://platform.claude.com/v1/oauth/token");
    assert_eq!(
        header_value(&sent[2].headers, "authorization").unwrap(),
        "Bearer at-fresh"
    );
}

#[tokio::test]
async fn a_failed_request_does_not_advance_continuity_and_its_replay_is_identical() {
    let rig = Rig::new(vec![
        completed("msg_r1", "req_011CBBBB1"),
        http_response(
            400,
            &[("content-type", "application/json")],
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"nope"}}"#,
        ),
        completed("msg_r2", "req_011CBBBB2"),
    ]);
    let first = json!({ "messages": json!([json!({ "role": "user", "content": "Retry me" })]) });
    rig.messages("claude-opus-5-6", HttpHeaders::new(), first, vec![])
        .await
        .unwrap();
    let failed = rig
        .messages(
            "claude-opus-5-6",
            HttpHeaders::new(),
            tool_round_trip("Retry me"),
            vec![],
        )
        .await;
    assert!(failed.is_err());
    rig.messages(
        "claude-opus-5-6",
        HttpHeaders::new(),
        tool_round_trip("Retry me"),
        vec![],
    )
    .await
    .unwrap();

    let (failed_body, replay) = (rig.body(1), rig.body(2));
    assert_eq!(billing_tag(&replay, "cc_turn_index").as_deref(), Some("2"));
    assert!(billing_tag(&replay, "cc_prev_req").is_none());
    assert_eq!(replay["diagnostics"]["previous_message_id"], Value::Null);
    assert_eq!(
        rig.header(1, "x-claude-code-prompt-id"),
        rig.header(2, "x-claude-code-prompt-id")
    );
    assert_eq!(failed_body, replay, "the replay of a failed request is byte-identical");
}

#[tokio::test]
async fn mimicry_keeps_unknown_betas_and_gates_managed_ones() {
    let rig = Rig::new(vec![completed("msg_b1", "req_011CCCCC1")]);
    let payload = json!({ "messages": json!([json!({ "role": "user", "content": "betas" })]) });
    rig.messages(
        "claude-opus-5-6",
        HttpHeaders::new(),
        payload,
        vec![
            "future-official-beta-2027-01-01".to_owned(),
            "context-1m-2025-08-07".to_owned(),
        ],
    )
    .await
    .unwrap();
    let beta = rig.header(0, "anthropic-beta").unwrap();
    let tokens: Vec<&str> = beta.split(',').collect();
    assert_eq!(&tokens[..2], ["claude-code-20250219", "oauth-2025-04-20"], "{beta}");
    // An unknown beta is forwarded, not dropped by a whitelist.
    assert!(tokens.contains(&"future-official-beta-2027-01-01"), "{beta}");
    assert!(tokens.contains(&"context-1m-2025-08-07"), "{beta}");
    // A managed beta whose body feature (an advisor tool) is absent and that
    // the caller did not ask for stays out.
    assert!(!tokens.contains(&"advisor-tool-2026-03-01"), "{beta}");
    let mut seen = std::collections::HashSet::new();
    assert!(
        tokens.iter().all(|token| seen.insert(*token)),
        "no duplicate betas: {beta}"
    );
}

#[tokio::test]
async fn non_claude_code_system_becomes_role_system_without_ack_on_modern_models_only() {
    let rig = Rig::new(vec![
        completed("msg_s1", "req_011CDDDD1"),
        completed("msg_s2", "req_011CDDDD2"),
    ]);
    let payload = || {
        json!({
            "system": json!([json!({ "type": "text", "text": "Answer briefly.", "cache_control": json!({ "type": "ephemeral" }) })]),
            "messages": json!([json!({ "role": "user", "content": "question" })]),
        })
    };
    rig.messages("claude-opus-5-6", HttpHeaders::new(), payload(), vec![])
        .await
        .unwrap();
    rig.messages("claude-sonnet-4-5-20250929", HttpHeaders::new(), payload(), vec![])
        .await
        .unwrap();

    let modern = rig.body(0);
    let messages = modern["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "no synthetic acknowledgement turn");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "system");
    assert_eq!(messages[1]["content"][0]["text"], "Answer briefly.");
    assert_eq!(messages[1]["content"][0]["cache_control"]["type"], "ephemeral");
    // The default prompt prefix is cached globally; 5.x defaults are present.
    assert_eq!(modern["system"][2]["cache_control"]["scope"], "global");
    assert_eq!(modern["output_config"]["effort"], "medium");
    assert_eq!(modern["thinking"]["type"], "adaptive");

    let legacy = rig.body(1);
    assert_eq!(legacy["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        legacy["messages"][0]["content"][0]["text"],
        "<system-reminder>\nAnswer briefly.\n</system-reminder>"
    );
    // Old models are not blindly patched with fields they may reject.
    for field in ["diagnostics", "output_config", "thinking"] {
        assert!(
            legacy.get(field).is_none(),
            "{field} must not be added to a Claude 4 model"
        );
    }
}

#[tokio::test]
async fn real_claude_code_keeps_entrypoint_unknown_members_and_gateway_headers() {
    let rig = Rig::new(vec![completed("msg_g1", "req_011CEEEEE1")]);
    let prompt_id = "0dd82d1c-16a3-48f7-bc07-f1c3534179c3";
    let mut headers = HttpHeaders::new();
    headers.set("accept", "application/json");
    headers.set("content-type", "application/json");
    headers.set("user-agent", "claude-cli/2.1.358 (external, cli)");
    headers.set("x-app", "cli");
    headers.set("anthropic-beta", "claude-code-20250219,oauth-2025-04-20");
    headers.set("anthropic-version", "2023-06-01");
    headers.set("x-claude-code-session-id", "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    headers.set("x-claude-code-prompt-id", prompt_id);
    headers.set("x-claude-code-dispatch-id", "dispatch-1");
    headers.set("x-claude-code-usage-limit", "tier-1");
    headers.set("anthropic-experimental-flag", "on");
    headers.set("authorization", "Bearer caller-key");
    let caller_user_id = sjson!({
        "device_id": "0".repeat(64),
        "account_uuid": "caller-foreign-account",
        "session_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "cc_entrypoint": "sdk-cli",
        "future_member": { "kept": true }
    })
    .to_string();
    let payload = json!({
        "system": json!([
            json!({ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.358.5fd; cc_entrypoint=sdk-cli; cch=00000;" }),
            json!({ "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." }),
        ]),
        "metadata": json!({ "user_id": caller_user_id }),
        "messages": json!([json!({ "role": "user", "content": "hi" })]),
    });
    rig.messages(
        "claude-sonnet-4-6",
        headers,
        payload,
        vec![
            "claude-code-20250219".to_owned(),
            "future-official-beta-2027-01-01".to_owned(),
        ],
    )
    .await
    .unwrap();

    let body = rig.body(0);
    let uid: Value = serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
    assert_eq!(uid["cc_entrypoint"], "sdk-cli");
    assert_eq!(uid["future_member"]["kept"], true);
    assert_eq!(uid["account_uuid"], "11111111-2222-3333-4444-555555555555");
    assert_ne!(uid["device_id"], "0".repeat(64));

    // `x-claude-code-*` / `anthropic-*` pass through; credentials do not.
    assert_eq!(rig.header(0, "x-claude-code-prompt-id").as_deref(), Some(prompt_id));
    assert_eq!(
        rig.header(0, "x-claude-code-dispatch-id").as_deref(),
        Some("dispatch-1")
    );
    assert_eq!(rig.header(0, "x-claude-code-usage-limit").as_deref(), Some("tier-1"));
    assert_eq!(rig.header(0, "anthropic-experimental-flag").as_deref(), Some("on"));
    assert_eq!(rig.header(0, "authorization").as_deref(), Some("Bearer at-cached"));
    // The genuine client's own order survives: the credential fills a slot
    // reserved behind `Accept` instead of being appended at the end.
    let names = header_names(&rig.fetcher.sent.lock()[0].headers);
    assert_in_order(
        &names,
        &["accept", "authorization", "content-type", "user-agent", "x-app"],
    );
    let accept = names.iter().position(|name| name == "accept").unwrap();
    assert_eq!(names[accept + 1], "authorization");
    assert_eq!(rig.header(0, "x-claude-1p-request-class").as_deref(), Some("main"));

    // oauth sits right behind claude-code; the new official beta survives.
    let beta = rig.header(0, "anthropic-beta").unwrap();
    let tokens: Vec<&str> = beta.split(',').collect();
    assert_eq!(&tokens[..2], ["claude-code-20250219", "oauth-2025-04-20"], "{beta}");
    assert!(tokens.contains(&"future-official-beta-2027-01-01"));

    // The genuine billing block keeps its own fields; missing turn tags are
    // completed from the same source as the prompt-id header; CCH is signed.
    assert_eq!(billing_tag(&body, "cc_entrypoint").as_deref(), Some("sdk-cli"));
    assert!(
        body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cc_version=2.1.358.5fd;")
    );
    assert_eq!(billing_tag(&body, "cc_prompt_id").as_deref(), Some(prompt_id));
    assert_eq!(billing_tag(&body, "cc_turn_origin").as_deref(), Some("sdk"));
    assert_ne!(billing_tag(&body, "cch").as_deref(), Some("00000"));
    // Genuine requests are not given fields the client did not choose.
    assert!(body.get("diagnostics").is_none());
}

#[tokio::test]
async fn cloaked_requests_reorder_top_level_keys_drop_default_auto_tool_choice_and_sign_final_bytes() {
    let rig = Rig::new(vec![
        completed("msg_ord_1", "req_011CORD01"),
        completed("msg_ord_2", "req_011CORD02"),
    ]);

    // 1. Cloaked non-CC request with out-of-order keys and default auto tool_choice.
    let cloaked_payload = floway_json::parse(
        r#"{"stop_sequences":["END"],"max_tokens":1024,"tool_choice":{"type":"auto"},"tools":[{"name":"echo","description":"echo","input_schema":{"type":"object"}}],"system":"be concise","messages":[{"role":"user","content":"hello 9360"}]}"#,
    )
    .unwrap();
    rig.messages("claude-opus-5-6", HttpHeaders::new(), cloaked_payload, vec![])
        .await
        .unwrap();

    // 2. Genuine Claude Code passthrough keeps its own key order and explicit default auto tool_choice.
    let session = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";
    let (genuine_headers, _) = genuine_request(session, "hi".into());
    let user_id = sjson!({ "device_id": "0".repeat(64), "account_uuid": "x", "session_id": session }).to_string();
    let genuine_payload = json!({
        "max_tokens": 128.0,
        "tool_choice": json!({ "type": "auto" }),
        "system": json!([
            json!({ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.358.5fd; cc_entrypoint=cli; cch=00000;" }),
            json!({ "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." }),
        ]),
        "metadata": json!({ "user_id": user_id }),
        "messages": json!([json!({ "role": "user", "content": "hi" })]),
        "model": "claude-opus-5-6",
        "stream": true,
    });
    rig.messages(
        "claude-opus-5-6",
        genuine_headers,
        genuine_payload,
        vec!["claude-code-20250219".to_owned(), "oauth-2025-04-20".to_owned()],
    )
    .await
    .unwrap();

    let sent = rig.fetcher.sent.lock();

    // Verify cloaked top-level key order matches native Claude Code wire order.
    let raw_cloaked = &sent[0].body;
    let parsed_cloaked = floway_json::parse(raw_cloaked).unwrap();
    let cloaked_keys: Vec<&str> = parsed_cloaked.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        cloaked_keys,
        vec![
            "model",
            "messages",
            "system",
            "tools",
            "metadata",
            "max_tokens",
            "thinking",
            "context_management",
            "output_config",
            "stop_sequences",
            "temperature",
            "diagnostics",
            "stream",
        ],
        "body: {raw_cloaked}"
    );
    assert!(parsed_cloaked.get("tool_choice").is_none());

    // Verify CCH was computed AFTER reordering (over the exact wire bytes).
    let cloaked_val: Value = serde_json::from_str(raw_cloaked).unwrap();
    let actual_cch = billing_tag(&cloaked_val, "cch").unwrap();
    let zeroed_wire = raw_cloaked.replacen(&format!("cch={actual_cch};"), "cch=00000;", 1);
    let expected_cch = compute_billing_cch_hex_from_zeroed_json(&zeroed_wire).unwrap();
    assert_eq!(actual_cch, expected_cch);

    // Verify genuine passthrough preserved key order and kept explicit tool_choice.
    let parsed_genuine = floway_json::parse(&sent[1].body).unwrap();
    let genuine_keys: Vec<&str> = parsed_genuine.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        genuine_keys,
        vec![
            "max_tokens",
            "tool_choice",
            "system",
            "metadata",
            "messages",
            "model",
            "stream"
        ]
    );
    assert_eq!(parsed_genuine.get("tool_choice"), Some(&json!({ "type": "auto" })));
}

#[tokio::test]
async fn strips_cross_provider_tool_use_signatures_on_messages_and_count_tokens() {
    let rig = Rig::new(vec![
        completed("msg_sig_1", "req_011CSIG01"),
        http_response(200, &[("content-type", "application/json")], r#"{"input_tokens":77}"#),
    ]);

    let messages_with_sigs = || {
        floway_json::parse(concat!(
            r#"{"messages":["#,
            r#"{"role":"user","content":"list files"},"#,
            r#"{"role":"assistant","content":["#,
            r#"{"type":"thinking","thinking":"plan","signature":"keep-thinking-sig"},"#,
            r#"{"type":"tool_use","id":"toolu_1","name":"Read","input":{"signature":"keep-input-sig"},"signature":"CiQBtoolsig"},"#,
            r#"{"type":"tool_use","id":"toolu_2","name":"Read","input":{},"signature":""},"#,
            r#"{"type":"tool_use","id":"toolu_3","name":"Read","input":{},"signature":null}"#,
            r#"]},"#,
            r#"{"role":"user","content":["#,
            r#"{"type":"tool_result","tool_use_id":"toolu_1","content":"a"},"#,
            r#"{"type":"tool_result","tool_use_id":"toolu_2","content":"b"},"#,
            r#"{"type":"tool_result","tool_use_id":"toolu_3","content":"c"}"#,
            r#"]}]}"#,
        ))
        .unwrap()
    };

    rig.messages("claude-sonnet-4-6", HttpHeaders::new(), messages_with_sigs(), vec![])
        .await
        .unwrap();

    // Also test count_tokens through the same upstream.
    let services = UpstreamServices {
        http: Arc::new(ScriptedHttp(rig.fetcher.clone())),
        capture: None,
        repo: rig.repo.clone(),
        files: Arc::new(FileStore::open(rig.files.path()).unwrap()),
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: TaskTracker::new(),
    };
    let ct_handler = rig
        .upstream
        .pipelines()
        .anthropic_messages_count_tokens
        .as_ref()
        .unwrap()
        .clone();
    let ct_ans = ct_handler(UpstreamCall::<AnthropicMessagesCountTokens> {
        upstream: Arc::new(UpstreamSnapshot::new(&rig.record, 1)),
        model: Arc::new(UpstreamModel {
            options: rig.upstream.default_options(),
            ..UpstreamModel::listed("claude-sonnet-4-6")
        }),
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: messages_with_sigs(),
            anthropic_beta: vec![],
        },
        services,
    })
    .await;
    assert_eq!(
        ct_ans.outcome.unwrap().body.get("input_tokens").and_then(Json::as_f64),
        Some(77.0)
    );

    let sent = rig.fetcher.sent.lock();
    for (idx, label) in [(0, "/v1/messages"), (1, "/v1/messages/count_tokens")] {
        let body: Value = serde_json::from_str(&sent[idx].body).unwrap();
        let blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["signature"], "keep-thinking-sig", "{label} thinking sig");
        assert_eq!(
            blocks[1]["input"]["signature"], "keep-input-sig",
            "{label} tool_use.input.signature"
        );
        for (block_idx, block) in blocks.iter().enumerate().skip(1) {
            assert!(
                block.get("signature").is_none(),
                "{label} tool_use[{block_idx}] still has signature: {}",
                sent[idx].body
            );
        }
    }

    // Verify CCH on /v1/messages was computed AFTER signature stripping.
    let raw_msg = &sent[0].body;
    let msg_val: Value = serde_json::from_str(raw_msg).unwrap();
    let actual_cch = billing_tag(&msg_val, "cch").unwrap();
    let zeroed_wire = raw_msg.replacen(&format!("cch={actual_cch};"), "cch=00000;", 1);
    assert_eq!(
        actual_cch,
        compute_billing_cch_hex_from_zeroed_json(&zeroed_wire).unwrap()
    );
}
