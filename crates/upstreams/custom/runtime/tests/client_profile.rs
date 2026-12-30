//! Integration tests for Custom upstream's opt-in Claude Code client
//! emulation profile (`clientProfile: "claude-code"`).

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse, ResponseBody, WebSocketDialer,
};
use floway_json::{Json, json};
use floway_platform::FileStore;
use floway_upstream_custom::{CustomUpstream, KIND, parse_custom_upstream_config};
use floway_upstream_runtime::ops::{AnthropicMessages, AnthropicMessagesCountTokens, MessagesRequest, UpstreamCall};
use floway_upstream_runtime::registry::Upstream;
use floway_upstream_runtime::services::{MutateState, UpstreamHttp, UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_shared::client_profiles::ClientProfile;
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::options::InlineSystem;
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

struct NoRepo;

impl UpstreamRuntimeRepo for NoRepo {
    fn now_ms(&self) -> i64 {
        1_700_000_000_000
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

struct Recorded {
    headers: Vec<(String, String)>,
    body: String,
}

struct ScriptedFetcher {
    responses: Mutex<VecDeque<HttpResponse>>,
    sent: Mutex<Vec<Recorded>>,
}

impl Fetcher for ScriptedFetcher {
    fn fetch(&self, req: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let body = match req.body {
                Some(floway_http::RequestBody::Bytes(b)) => String::from_utf8_lossy(&b).into_owned(),
                Some(floway_http::RequestBody::Replayable(body)) => {
                    let b = floway_http::read_replayable_body(&*body).await.unwrap_or_default();
                    String::from_utf8_lossy(&b).into_owned()
                }
                None => String::new(),
            };
            self.sent.lock().push(Recorded {
                headers: req.headers,
                body,
            });
            Ok(self.responses.lock().pop_front().unwrap())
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

fn http_response(status: u16, content_type: &str, body: impl Into<Bytes>) -> HttpResponse {
    let mut map = HeaderMap::new();
    map.insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_str(content_type).unwrap(),
    );
    let bytes: Bytes = body.into();
    HttpResponse {
        status,
        status_text: String::new(),
        headers: map,
        body: ResponseBody::from_stream(Box::pin(futures_util::stream::once(async move { Ok(bytes) }))),
    }
}

fn custom_cc_record() -> UpstreamRecord {
    UpstreamRecord {
        id: "up-custom-cc".to_owned(),
        name: "Relay".to_owned(),
        kind: KIND.to_owned(),
        enabled: true,
        usage_refresh_interval_minutes: 0,
        config: sjson!({
            "baseUrl": "https://relay.example.com",
            "apiKey": "sk-relay",
            "endpoints": { "anthropicMessages": {} },
            "clientProfile": "claude-code",
            "ingressHeadersRules": [],
            "modelsFetch": { "enabled": false, "authStyle": "x-api-key" }
        }),
        state: Value::Null,
        sort_order: 0,
        created_at: "2026-12-23T00:00:00.000Z".to_owned(),
        updated_at: "2026-12-23T00:00:00.000Z".to_owned(),
        option_overrides: Default::default(),
        disabled_public_model_ids: Vec::new(),
        proxy_fallback_list: Vec::new(),
        model_prefix: None,
        hue: 120,
    }
}

#[test]
fn parses_client_profile_and_adjusts_option_defaults() {
    let record = custom_cc_record();
    let cfg = parse_custom_upstream_config(&record.config).unwrap();
    assert_eq!(cfg.client_profile, Some(ClientProfile::ClaudeCode));
    assert_eq!(cfg.to_config()["clientProfile"], Value::String("claude-code".into()));

    let upstream = CustomUpstream::default();
    let defaults = upstream.option_defaults_for_record(&record);
    assert!(!defaults.anthropic_messages_strip_billing_attribution);
    assert_eq!(defaults.inline_system, InlineSystem::RewriteDisallowed);

    let mut plain = record.clone();
    plain.config.as_object_mut().unwrap().shift_remove("clientProfile");
    let plain_defaults = upstream.option_defaults_for_record(&plain);
    assert!(plain_defaults.anthropic_messages_strip_billing_attribution);
    assert_eq!(plain_defaults.inline_system, InlineSystem::Keep);
}

#[tokio::test]
async fn custom_claude_code_profile_reshapes_non_cc_and_preserves_cc_and_omits_oauth_beta() {
    let record = custom_cc_record();
    let upstream = CustomUpstream::default();
    let sse = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let fetcher = Arc::new(ScriptedFetcher {
        responses: Mutex::new(VecDeque::from([
            http_response(200, "text/event-stream", sse),
            http_response(200, "application/json", r#"{"input_tokens":42}"#),
        ])),
        sent: Mutex::new(Vec::new()),
    });

    let tmp = tempfile::tempdir().unwrap();
    let make_services = || UpstreamServices {
        http: Arc::new(ScriptedHttp(fetcher.clone())),
        capture: None,
        repo: Arc::new(NoRepo),
        files: Arc::new(FileStore::open(tmp.path()).unwrap()),
        images: Arc::new(NoImages),
        web_sockets: None,
        graceful_interrupt: None,
        responses_session: None,
        background: TaskTracker::new(),
    };

    let model = Arc::new(UpstreamModel {
        options: upstream.option_defaults_for_record(&record),
        ..UpstreamModel::listed("claude-opus-5-5")
    });

    // 1. /messages for non-CC client -> reshaped with Lean template, x-api-key, NO oauth-2025-04-20 beta
    let handler = upstream.pipelines().anthropic_messages.as_ref().unwrap();
    let call = UpstreamCall::<AnthropicMessages> {
        upstream: Arc::new(UpstreamSnapshot::new(&record, 1)),
        model: model.clone(),
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: json!({
                "system": "Custom prompt",
                "messages": json!([json!({ "role": "user", "content": "Hello from SDK" })])
            }),
            anthropic_beta: vec![],
        },
        services: make_services(),
    };
    let ans = handler(call).await;
    let events: Vec<Json> = ans.outcome.unwrap().body.map(|r| r.unwrap()).collect().await;
    assert_eq!(events.len(), 1);

    // 2. /messages/count_tokens for non-CC client -> reshaped headers, body NOT mimicked
    let ct_handler = upstream.pipelines().anthropic_messages_count_tokens.as_ref().unwrap();
    let ct_call = UpstreamCall::<AnthropicMessagesCountTokens> {
        upstream: Arc::new(UpstreamSnapshot::new(&record, 1)),
        model,
        headers: Arc::new(HttpHeaders::new()),
        request: MessagesRequest {
            payload: json!({
                "system": "Keep me intact",
                "messages": json!([json!({ "role": "user", "content": "Count this" })])
            }),
            anthropic_beta: vec![],
        },
        services: make_services(),
    };
    let ct_ans = ct_handler(ct_call).await;
    assert_eq!(
        ct_ans.outcome.unwrap().body.get("input_tokens").and_then(Json::as_f64),
        Some(42.0)
    );

    let sent = fetcher.sent.lock();
    assert_eq!(sent.len(), 2);

    // Verify /messages headers & body
    assert!(
        sent[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-api-key") && v == "sk-relay")
    );
    let beta = sent[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert!(beta.contains("claude-code-20250219"));
    assert!(!beta.contains("oauth-2025-04-20"));
    let body0: Value = serde_json::from_str(&sent[0].body).unwrap();
    let sys = body0["system"].as_array().unwrap();
    assert_eq!(sys.len(), 3);
    assert!(sys[2]["text"].as_str().unwrap().contains("# Harness"));

    // Verify /messages/count_tokens did NOT mimic body, but DID apply CC headers
    assert!(
        sent[1]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("user-agent") && v.starts_with("claude-cli/2.1.358"))
    );
    let body1: Value = serde_json::from_str(&sent[1].body).unwrap();
    assert_eq!(body1["system"], Value::String("Keep me intact".into()));
}
