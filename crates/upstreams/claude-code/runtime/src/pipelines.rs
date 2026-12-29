//! Data-plane Anthropic Messages and Count-Tokens pipelines for Claude Code
//! subscription upstreams. Port of `upstreams/claude-code/runtime/src/pipelines`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use anyhow::{Context as _, Error, Result};
use async_stream::stream;
use floway_http::HttpHeaders;
use floway_json::date;
use floway_json::string::truncated;
use floway_json::{Json, ObjectExt as _, Unspiller, json};
use floway_protocols::anthropic_messages::MessagesDecoder;
use floway_protocols::common::{BufferedHttpBody, Decoded, HttpRequestBody, SseReadable, StreamDecoder};
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::client_profiles::claude_code::{
    ClaudeCodeDeviceProfile, ClaudeCodeProfileInput, ContinuityStore, ContinuityTicket, ToolCloakMap, TurnInput,
    apply_turn_continuity, billing_text_cch_range, compute_billing_cch_hex_from_zeroed_json,
    is_allowed_claude_code_inbound_header, order_top_level_keys, restore_tool_names_in_event,
    strip_tool_use_signatures,
};
use floway_upstream_runtime::compose::{streamed_with_model, with_model};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::oauth::find_error;
use floway_upstream_runtime::ops::{
    AnthropicMessages, AnthropicMessagesCountTokens, EventStream, OperationOk, UpstreamCall, UpstreamPipelines,
    decode_error_body, decode_response,
};
use floway_upstream_runtime::send::{Exchange, FramedBody, FramedResponse, SseStream, exchange};
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, UpstreamServices, record_upstream_metrics};
use floway_upstream_runtime::{OperationError, OutboundHttpRequest, ResponseHead, UpstreamContractError};
use futures_util::StreamExt as _;
use parking_lot::Mutex;
use serde_json::{Value, json as serde_json};

use crate::access_token::{AccessTokenLease, AccessTokens, Holder};
use crate::auth::oauth::{SessionTerminatedError, parse_retry_after_ms};
use crate::client_profile::shape_claude_code_request;
use crate::constants::{ANTHROPIC_COUNT_TOKENS_ENDPOINT, ANTHROPIC_MESSAGES_ENDPOINT};
use crate::quota::{ClaudeCodeQuotaSnapshot, claude_code_rate_limited_until, parse_claude_code_quota_headers};
use crate::state::{
    AccountHealth, ClaudeCodeAccountCredential, ClaudeCodeQuotaSnapshotEntry, TokenKind, claude_code_quota_metrics,
    read_claude_code_upstream_state, replace_sole_account,
};
use crate::terminal_sentinel::{detect_terminal_sentinel, is_fast_mode_entitlement_error};

type MessagesCall = UpstreamCall<AnthropicMessages>;
type CountTokensCall = UpstreamCall<AnthropicMessagesCountTokens>;
type MessagesAnswer = Exchange<OperationOk<EventStream>>;
type CountTokensAnswer = Exchange<OperationOk<Json>>;

const STREAM_DIAGNOSTIC_FRAME_LIMIT: usize = 3;
const STREAM_DIAGNOSTIC_FRAME_DATA_CHARS: usize = 256;

const OVERLOAD_529_DEFAULT_MS: u64 = 120_000;
const OVERLOAD_529_MIN_MS: u64 = 15_000;
const OVERLOAD_529_MAX_MS: u64 = 600_000;

const HEADERLESS_429_DEFAULT_MS: u64 = 60_000;
const HEADERLESS_429_MIN_MS: u64 = 5_000;
const HEADERLESS_429_MAX_MS: u64 = 600_000;

/// Fields Anthropic's `/v1/messages/count_tokens` endpoint rejects.
const COUNT_TOKENS_DISALLOWED_FIELDS: &[&str] = &[
    "metadata",
    "context_management",
    "diagnostics",
    "stream",
    "max_tokens",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
    "service_tier",
    "speed",
];

#[derive(Debug, Clone)]
struct CooldownEntry {
    until_ms: i64,
    status: u16,
    reason: &'static str,
}

/// Shared in-memory runtime caches per Claude Code upstream instance:
/// per-account device fingerprints, temporary 529/429 cooldown windows, and the
/// bounded (1 h TTL) conversation continuity that links one request to the
/// previous response.
#[derive(Default)]
pub struct ClaudeCodeRuntimeCaches {
    device_profiles: Mutex<HashMap<String, ClaudeCodeDeviceProfile>>,
    cooldowns: Mutex<HashMap<(String, Option<String>), CooldownEntry>>,
    continuity: ContinuityStore,
}

impl ClaudeCodeRuntimeCaches {
    pub fn resolve_device_profile(
        &self,
        upstream_id: &str,
        account: &ClaudeCodeAccountCredential,
    ) -> ClaudeCodeDeviceProfile {
        let mut profiles = self.device_profiles.lock();
        let profile = profiles.entry(upstream_id.to_owned()).or_insert_with(|| {
            account
                .device_fingerprint
                .clone()
                .unwrap_or_else(|| ClaudeCodeDeviceProfile::for_account(&account.account_uuid))
        });
        // A profile persisted under an older default would otherwise keep
        // presenting that version forever.
        profile.refresh_stale_version();
        profile.clone()
    }

    pub fn observe_cc_headers(&self, upstream_id: &str, headers: &HttpHeaders) {
        if let Some(profile) = self.device_profiles.lock().get_mut(upstream_id) {
            profile.observe_client_headers(headers);
        }
    }

    fn active_cooldown(&self, upstream_id: &str, model_id: &str, now_ms: i64) -> Option<CooldownEntry> {
        let mut guard = self.cooldowns.lock();
        let account_key = (upstream_id.to_owned(), None);
        if let Some(entry) = guard.get(&account_key) {
            if entry.until_ms > now_ms {
                return Some(entry.clone());
            }
            guard.remove(&account_key);
        }
        let model_key = (upstream_id.to_owned(), Some(model_id.to_owned()));
        if let Some(entry) = guard.get(&model_key) {
            if entry.until_ms > now_ms {
                return Some(entry.clone());
            }
            guard.remove(&model_key);
        }
        None
    }

    fn record_overload_529(&self, upstream_id: &str, now_ms: i64, retry_after_ms: Option<u64>) {
        let delay = retry_after_ms
            .unwrap_or(OVERLOAD_529_DEFAULT_MS)
            .clamp(OVERLOAD_529_MIN_MS, OVERLOAD_529_MAX_MS);
        self.cooldowns.lock().insert(
            (upstream_id.to_owned(), None),
            CooldownEntry {
                until_ms: now_ms + delay as i64,
                status: 529,
                reason: "overloaded",
            },
        );
    }

    fn record_headerless_429(&self, upstream_id: &str, model_id: &str, now_ms: i64, retry_after_ms: Option<u64>) {
        let delay = retry_after_ms
            .unwrap_or(HEADERLESS_429_DEFAULT_MS)
            .clamp(HEADERLESS_429_MIN_MS, HEADERLESS_429_MAX_MS);
        self.cooldowns.lock().insert(
            (upstream_id.to_owned(), Some(model_id.to_owned())),
            CooldownEntry {
                until_ms: now_ms + delay as i64,
                status: 429,
                reason: "rate_limited",
            },
        );
    }

    fn clear_cooldown(&self, upstream_id: &str, model_id: &str) {
        let mut guard = self.cooldowns.lock();
        guard.remove(&(upstream_id.to_owned(), None));
        guard.remove(&(upstream_id.to_owned(), Some(model_id.to_owned())));
    }
}

fn synthetic_503(message: &str) -> OperationError {
    OperationError::Protocol {
        head: ResponseHead {
            status: 503,
            headers: HttpHeaders::new(),
        },
        error: json!({
            "type": "error",
            "error": json!({
                "type": "claude_code_upstream_unavailable",
                "message": message,
            }),
        }),
    }
}

fn synthetic_529(message: &str, retry_after_seconds: u64) -> OperationError {
    let mut headers = HttpHeaders::new();
    headers.set("retry-after", retry_after_seconds.to_string());
    OperationError::Protocol {
        head: ResponseHead { status: 529, headers },
        error: json!({
            "type": "error",
            "error": json!({
                "type": "overloaded_error",
                "message": message,
            }),
        }),
    }
}

fn synthetic_429_seconds(message: &str, retry_after_seconds: u64) -> OperationError {
    let mut headers = HttpHeaders::new();
    headers.set("retry-after", retry_after_seconds.to_string());
    OperationError::Protocol {
        head: ResponseHead { status: 429, headers },
        error: json!({
            "type": "error",
            "error": json!({
                "type": "rate_limit_error",
                "message": message,
            }),
        }),
    }
}

fn synthetic_429(message: &str, retry_at_iso: &str, now_ms: i64) -> OperationError {
    let retry_after_seconds = date::parse(retry_at_iso)
        .map(|reset_ms| ((reset_ms - now_ms) as f64 / 1000.0).ceil().max(0.0) as u64)
        .unwrap_or(0);
    synthetic_429_seconds(message, retry_after_seconds)
}

/// Reserves an empty `Authorization` slot right behind `Accept`, as the
/// mimicry profile does, so `set_secret` fills it in place and a genuine
/// client's header order survives. Headers without `Accept` keep the secret's
/// default (appended) position.
fn reserve_authorization_slot(headers: HttpHeaders) -> HttpHeaders {
    // Inbound headers are filtered to plain values; anything else is left as is.
    if headers.has("authorization")
        || !headers.has("accept")
        || headers.iter().any(|entry| entry.plain_value().is_none())
    {
        return headers;
    }
    let mut out = HttpHeaders::new();
    let mut reserved = false;
    for entry in headers.iter() {
        let value = entry.plain_value().unwrap_or_default();
        out.append(&entry.name, value);
        if !reserved && entry.name.eq_ignore_ascii_case("accept") {
            out.append("Authorization", "");
            reserved = true;
        }
    }
    out
}

fn filter_inbound_headers(inbound: &HttpHeaders) -> HttpHeaders {
    let mut out = HttpHeaders::new();
    for entry in inbound.iter() {
        let lower = entry.name.to_ascii_lowercase();
        if is_allowed_claude_code_inbound_header(&lower)
            && let Some(value) = entry.plain_value()
        {
            out.append(&entry.name, value);
        }
    }
    out
}

fn one_line_error(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    match truncated(&collapsed, 509) {
        Some(prefix) if collapsed.len() > 512 => format!("{prefix}..."),
        _ => collapsed,
    }
}

/// Signs the `cch=00000` placeholder inside `system[0].text` over the exact
/// serialized outgoing JSON payload (matching CLIProxyAPI's signed OAuth path).
///
/// The digits are located structurally in `payload.system[0].text`, never by
/// searching the serialized body, so a billing header pasted into a message or
/// tool result is neither rewritten nor mistaken for the real one. Spilled
/// text is read back first (`unspill`) so the digest covers the bytes that are
/// actually sent. Any failure propagates: an unsigned body is never sent.
fn sign_cch_in_body(body: &mut HttpRequestBody, unspill: impl FnOnce(&Json) -> Result<Json>) -> Result<()> {
    let HttpRequestBody::Json(payload) = body else {
        return Ok(());
    };
    sign_cch_in_payload(payload, unspill)
}

fn billing_cch_slot(payload: &Json) -> Option<&str> {
    payload
        .get("system")
        .and_then(Json::as_array)
        .and_then(|system| system.first())
        .and_then(|block| block.get("text"))
        .and_then(Json::as_str)
        .filter(|text| billing_text_cch_range(text).is_some())
}

fn write_billing_cch(payload: &mut Json, digits: &str) -> Result<()> {
    let block = payload
        .as_object_mut()
        .and_then(|object| object.get_mut("system"))
        .and_then(Json::as_array_mut)
        .and_then(|system| system.first_mut())
        .and_then(Json::as_object_mut)
        .context("system[0] disappeared while signing the billing block")?;
    let mut text = block
        .get("text")
        .and_then(Json::as_str)
        .map(str::to_owned)
        .context("system[0].text is not inline text")?;
    let range = billing_text_cch_range(&text).context("system[0].text lost its cch digits")?;
    text.replace_range(range, digits);
    block.set("text", text);
    Ok(())
}

fn sign_cch_in_payload(payload: &mut Json, unspill: impl FnOnce(&Json) -> Result<Json>) -> Result<()> {
    if billing_cch_slot(payload).is_none() {
        return Ok(());
    }
    let mut view = if payload.contains_lazy_text() {
        unspill(payload).context("Could not read spilled text back to sign the billing block")?
    } else {
        payload.clone()
    };
    // A genuine client may send its own digits: the digest is always over the
    // zeroed form.
    write_billing_cch(&mut view, "00000")?;
    let serialized = view
        .stringify()
        .context("Could not serialize the request to sign the billing block")?;
    let digest = compute_billing_cch_hex_from_zeroed_json(&serialized)
        .context("Could not compute the billing block CCH digest")?;
    write_billing_cch(payload, &digest)
}

/// A request's place in its conversation, committed once its response
/// completes so the next request can chain to it.
struct ContinuityCommit {
    ticket: ContinuityTicket,
    repo: Arc<dyn UpstreamRuntimeRepo>,
}

/// What the stream decoder learns from the events it forwards.
struct StreamProgress {
    terminal_event: Option<&'static str>,
    message_id: Option<String>,
    /// Anthropic's `request-id` (or `x-request-id`) response header.
    request_id: Option<String>,
    commit: Option<ContinuityCommit>,
}

impl StreamProgress {
    /// Tracks the terminal event and the message ID. A completed message
    /// (`message_stop`, after a `message_start` carrying an ID) commits the
    /// conversation state right away, not when the consumer next polls.
    fn observe(&mut self, event: &Json) {
        match event.get("type").and_then(Json::as_str) {
            Some("message_start") => {
                if let Some(id) = event
                    .get("message")
                    .and_then(|message| message.get("id"))
                    .and_then(Json::as_str)
                {
                    self.message_id = Some(id.to_owned());
                }
            }
            Some("message_stop") => {
                self.terminal_event = Some("message_stop");
                if let (Some(commit), Some(message_id)) = (self.commit.take(), self.message_id.as_deref()) {
                    commit
                        .ticket
                        .commit(message_id, self.request_id.as_deref(), commit.repo.now_ms());
                }
            }
            Some("error") => self.terminal_event = Some("error"),
            _ => {}
        }
    }
}

fn decode_claude_code_stream(
    mut frames: SseStream,
    model_id: String,
    head: &ResponseHead,
    tool_cloak: Option<ToolCloakMap>,
    commit: Option<ContinuityCommit>,
) -> EventStream {
    let request_id = head
        .headers
        .get("request-id")
        .or_else(|| head.headers.get("x-request-id"))
        .map(str::to_owned);
    let cf_ray = head.headers.get("cf-ray").map(str::to_owned);
    let trace_response = head.headers.get("traceresponse").map(str::to_owned);

    Box::pin(stream! {
        let mut decoder = MessagesDecoder;
        let mut raw_sse_frame_count: usize = 0;
        let mut raw_sse_frames: VecDeque<Value> = VecDeque::with_capacity(STREAM_DIAGNOSTIC_FRAME_LIMIT + 1);
        let mut progress = StreamProgress {
            terminal_event: None,
            message_id: None,
            request_id: request_id.clone(),
            commit,
        };
        let mut stream_error: Option<String> = None;

        loop {
            let frame = match frames.next().await {
                Some(Ok(frame)) => frame,
                Some(Err(failure)) => {
                    stream_error = Some(one_line_error(&failure.to_string()));
                    yield Err(failure);
                    break;
                }
                None => {
                    if let Err(error) = decoder.finish() {
                        stream_error = Some(one_line_error(&error.to_string()));
                        yield Err(error.into());
                    }
                    break;
                }
            };

            if let SseReadable::Event(ref sse_frame) = frame {
                raw_sse_frame_count += 1;
                let data = if sse_frame.data.len() > STREAM_DIAGNOSTIC_FRAME_DATA_CHARS {
                    match truncated(&sse_frame.data, STREAM_DIAGNOSTIC_FRAME_DATA_CHARS - 3) {
                        Some(prefix) => format!("{prefix}..."),
                        None => sse_frame.data.clone(),
                    }
                } else {
                    sse_frame.data.clone()
                };
                raw_sse_frames.push_back(serde_json!({
                    "event": sse_frame.event,
                    "data": data,
                }));
                if raw_sse_frames.len() > STREAM_DIAGNOSTIC_FRAME_LIMIT {
                    raw_sse_frames.pop_front();
                }
            }

            match decoder.frame(&frame) {
                Ok(Decoded::Skip) => {}
                Ok(Decoded::Event(mut event)) => {
                    if let Some(map) = &tool_cloak {
                        restore_tool_names_in_event(map, &mut event);
                    }
                    progress.observe(&event);
                    yield Ok(event);
                }
                Ok(Decoded::Last(mut event)) => {
                    if let Some(map) = &tool_cloak {
                        restore_tool_names_in_event(map, &mut event);
                    }
                    progress.observe(&event);
                    frames.finish();
                    yield Ok(event);
                    break;
                }
                Ok(Decoded::Rest(events)) => {
                    frames.finish();
                    for mut event in events {
                        if let Some(map) = &tool_cloak {
                            restore_tool_names_in_event(map, &mut event);
                        }
                        progress.observe(&event);
                        yield Ok(event);
                    }
                    break;
                }
                Ok(Decoded::End) => {
                    frames.finish();
                    break;
                }
                Err(error) => {
                    stream_error = Some(one_line_error(&error.to_string()));
                    yield Err(error.into());
                    break;
                }
            }
        }

        let terminal_event = progress.terminal_event;
        if terminal_event.is_none() || stream_error.is_some() {
            let last_frames = Value::Array(raw_sse_frames.into_iter().collect()).to_string();
            tracing::warn!(
                model = %model_id,
                request_id = request_id.as_deref().unwrap_or(""),
                cf_ray = cf_ray.as_deref().unwrap_or(""),
                trace_response = trace_response.as_deref().unwrap_or(""),
                raw_sse_frames = raw_sse_frame_count,
                terminal_event = terminal_event.unwrap_or(""),
                error = stream_error.as_deref().unwrap_or(""),
                last_sse_frames = %last_frames,
                "claude_code_messages_stream_incomplete"
            );
        }
    })
}

/// Most of an error body kept when it arrives framed as server-sent events.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// A non-2xx response framed as SSE, which must classify like any other error
/// (401 refresh, 429/529 cooldown) rather than reach the caller as a stream.
/// The frames' data is read back as the error body; a read failure keeps what
/// arrived, since the status line already decides the classification.
async fn error_from_sse(head: ResponseHead, mut frames: SseStream) -> OperationError {
    let mut text = String::new();
    while text.len() < ERROR_BODY_LIMIT {
        let piece = match frames.next().await {
            Some(Ok(SseReadable::Event(frame))) => frame.data,
            Some(Ok(SseReadable::Raw(raw))) => raw,
            Some(Err(_)) | None => break,
        };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&piece);
    }
    frames.finish();
    let body = match floway_json::parse(&text) {
        Ok(json) => BufferedHttpBody::Json(json),
        Err(_) => BufferedHttpBody::Text(text),
    };
    decode_error_body::<AnthropicMessages>(head, body)
}

async fn decode_framed_messages(
    model_id: &str,
    response: FramedResponse,
    tool_cloak: Option<ToolCloakMap>,
    commit: Option<ContinuityCommit>,
) -> Result<OperationOk<EventStream>, OperationError> {
    let FramedResponse { head, body } = response;
    if !head.is_success() {
        return Err(match body {
            FramedBody::Buffered(body) => decode_error_body::<AnthropicMessages>(head, body),
            FramedBody::Sse(frames) => error_from_sse(head, frames).await,
        });
    }
    match body {
        FramedBody::Sse(frames) => {
            let stream = decode_claude_code_stream(frames, model_id.to_owned(), &head, tool_cloak, commit);
            Ok(OperationOk { head, body: stream })
        }
        FramedBody::Buffered(body) => {
            use floway_protocols::common::media_type::MediaType;
            let announced_sse = head
                .content_type()
                .and_then(MediaType::parse)
                .is_some_and(|media| media.is_event_stream());
            if announced_sse && matches!(body, BufferedHttpBody::None) {
                let message = format!("Upstream returned {} text/event-stream with empty body", head.status);
                return Err(OperationError::after_head(
                    &head,
                    UpstreamContractError::new(message, &head, "<empty>"),
                ));
            }
            let snippet = body_snippet(&body);
            let message = format!(
                "Upstream returned {} with content-type \"{}\" instead of text/event-stream for streaming operation \"anthropicMessages\". Body: {snippet}",
                head.status,
                head.content_type().unwrap_or("unknown"),
            );
            Err(OperationError::after_head(
                &head,
                UpstreamContractError::new(message, &head, snippet),
            ))
        }
    }
}

async fn persist_quota_snapshot(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    model_id: &str,
    snapshot: ClaudeCodeQuotaSnapshot,
) -> Result<()> {
    let fetched_at = repo.now_ms();
    let model = model_id.to_owned();
    let snap_for_save = snapshot.clone();
    let prior_info = Arc::new(parking_lot::Mutex::new(None::<(String, Option<String>)>));
    let prior_capture = prior_info.clone();

    let write = move |current: Value, _| {
        let state = read_claude_code_upstream_state(&current)?;
        let prev = state.sole();
        *prior_capture.lock() = Some((
            prev.account_uuid.clone(),
            prev.quota_snapshot.as_ref().and_then(|q| q.data.status.clone()),
        ));
        let next = replace_sole_account(state, |mut account| {
            account.quota_snapshot = Some(ClaudeCodeQuotaSnapshotEntry {
                fetched_at: fetched_at as f64,
                model_id: Some(model.clone()),
                data: snap_for_save.clone(),
            });
            account
        });
        Ok(next.to_value())
    };
    repo.save_state(upstream_id, Box::new(write)).await?;

    let metrics = claude_code_quota_metrics(&snapshot);
    record_upstream_metrics(repo, upstream_id, &metrics, fetched_at).await?;

    if let Some((account_uuid, prior_status)) = prior_info.lock().take()
        && prior_status != snapshot.status
    {
        tracing::info!(
            upstream_id,
            account_uuid = %account_uuid,
            from_status = prior_status.as_deref().unwrap_or(""),
            to_status = snapshot.status.as_deref().unwrap_or(""),
            reset_at_iso = snapshot.reset.as_deref().unwrap_or(""),
            representative_claim = snapshot.representative_claim.as_deref().unwrap_or(""),
            model = model_id,
            "claude_code_quota_state_transition"
        );
    }
    Ok(())
}

/// Returns `true` if `anthropic-ratelimit-*` headers were present and captured.
fn capture_quota(services: &UpstreamServices, upstream_id: &str, model_id: &str, framed: &FramedResponse) -> bool {
    let should_capture = framed.head.is_success() || framed.head.status == 429;
    if !should_capture {
        return false;
    }
    let snapshot = parse_claude_code_quota_headers(&framed.head.headers);
    if snapshot.raw.is_empty() {
        return false;
    }
    let repo = services.repo.clone();
    let upstream_id = upstream_id.to_owned();
    let model_id = model_id.to_owned();
    services.background.spawn(async move {
        if let Err(error) = persist_quota_snapshot(&*repo, &upstream_id, &model_id, snapshot).await {
            tracing::warn!(
                upstream_id = %upstream_id,
                model = %model_id,
                error = %error,
                "Claude Code quota snapshot persistence failed"
            );
        }
    });
    true
}

fn extract_error_body_text(error: &OperationError) -> Option<String> {
    match error {
        OperationError::Protocol { error, .. } => error.stringify().ok(),
        OperationError::Raw { body, .. } => match body {
            BufferedHttpBody::Json(value) => value.stringify().ok(),
            _ => Some(body_snippet(body)),
        },
        _ => None,
    }
}

async fn persist_terminal_account_state(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    terminal_message: &str,
    reason: &'static str,
    upstream_status: u16,
) -> Result<()> {
    let flipped_at = date::iso_string(repo.now_ms());
    let msg = terminal_message.to_owned();
    let flipped = Arc::new(parking_lot::Mutex::new(None::<(String, AccountHealth)>));
    let flipped_capture = flipped.clone();

    let write = move |current: Value, _| {
        let state = read_claude_code_upstream_state(&current)?;
        let prev = state.sole();
        if prev.state != AccountHealth::Active {
            *flipped_capture.lock() = None;
            return Ok(current);
        }
        *flipped_capture.lock() = Some((prev.account_uuid.clone(), prev.state));
        let next = replace_sole_account(state, |mut account| {
            account.state = AccountHealth::RefreshFailed;
            account.state_message = Some(msg.clone());
            account.state_updated_at = flipped_at.clone();
            account.access_token = None;
            account
        });
        Ok(next.to_value())
    };
    repo.save_state(upstream_id, Box::new(write)).await?;

    if let Some((account_uuid, from_state)) = flipped.lock().take() {
        tracing::warn!(
            upstream_id,
            account_uuid = %account_uuid,
            from_state = from_state.as_str(),
            to_state = "refresh_failed",
            reason,
            upstream_status,
            message = terminal_message,
            "claude_code_account_state_flip"
        );
    }
    Ok(())
}

fn observe_error_side_effects<T>(
    services: &UpstreamServices,
    caches: &ClaudeCodeRuntimeCaches,
    upstream_id: &str,
    model_id: &str,
    answer: &Exchange<OperationOk<T>>,
) {
    let Err(error) = &answer.outcome else {
        caches.clear_cooldown(upstream_id, model_id);
        return;
    };
    let head = match error {
        OperationError::Protocol { head, .. } | OperationError::Raw { head, .. } => head,
        _ => return,
    };
    let body_text = extract_error_body_text(error);
    let now_ms = services.repo.now_ms();

    // 1. 529 overloaded -> temporary account-level overload cooldown.
    if head.status == 529 {
        let retry_ms = parse_retry_after_ms(&head.headers);
        caches.record_overload_529(upstream_id, now_ms, retry_ms);
        return;
    }

    // 2. Ordinary 429 without unified rate-limit headers -> short model-level
    //    fallback cooldown, skipping request-scoped fast-mode entitlement errors.
    if head.status == 429 {
        let has_unified = !parse_claude_code_quota_headers(&head.headers).raw.is_empty();
        let is_fast_entitlement = body_text
            .as_deref()
            .is_some_and(|text| is_fast_mode_entitlement_error(head.status, text));
        if !has_unified && !is_fast_entitlement {
            let retry_ms = parse_retry_after_ms(&head.headers);
            caches.record_headerless_429(upstream_id, model_id, now_ms, retry_ms);
        }
        return;
    }

    // 3. 400/403 credential-class terminal sentinels -> flip account state.
    if head.status != 400 && head.status != 403 {
        return;
    }
    let Some(body_text) = body_text else {
        return;
    };
    let Some(sentinel) = detect_terminal_sentinel(head.status, &body_text) else {
        return;
    };
    tracing::warn!(
        upstream_id,
        upstream_status = head.status,
        reason = sentinel.reason,
        "claude_code_terminal_sentinel_detected"
    );
    let repo = services.repo.clone();
    let upstream_id = upstream_id.to_owned();
    let status = head.status;
    services.background.spawn(async move {
        if let Err(err) =
            persist_terminal_account_state(&*repo, &upstream_id, &sentinel.message, sentinel.reason, status).await
        {
            tracing::warn!(
                upstream_id = %upstream_id,
                upstream_status = status,
                reason = sentinel.reason,
                error = %err,
                "Claude Code terminal sentinel state flip failed"
            );
        }
    });
}

fn map_token_error(error: Error) -> OperationError {
    if let Some(ended) = find_error::<SessionTerminatedError>(&error) {
        return synthetic_503(&format!("Claude Code refresh failed: {}", ended.upstream_message));
    }
    OperationError::from_token_failure(error)
}

async fn load_account(
    services: &UpstreamServices,
    caches: &ClaudeCodeRuntimeCaches,
    upstream_id: &str,
    model_id: &str,
) -> Result<ClaudeCodeAccountCredential, OperationError> {
    let read = async || -> Result<ClaudeCodeAccountCredential> {
        let stored = services.repo.get_by_id(upstream_id).await?;
        let (record, _) =
            stored.with_context(|| format!("Claude Code upstream {upstream_id} disappeared mid-request"))?;
        Ok(read_claude_code_upstream_state(&record.state)?.accounts[0].clone())
    };
    let account = read().await.map_err(OperationError::Internal)?;
    if account.state != AccountHealth::Active {
        let msg = account.state_message.as_deref().unwrap_or("");
        return Err(synthetic_503(&format!(
            "Claude Code account is {}: {msg}",
            account.state.as_str()
        )));
    }
    let now_ms = services.repo.now_ms();
    if let Some(cooldown) = caches.active_cooldown(upstream_id, model_id, now_ms) {
        let retry_secs = ((cooldown.until_ms - now_ms) as f64 / 1000.0).ceil().max(1.0) as u64;
        if cooldown.status == 529 {
            return Err(synthetic_529(
                &format!("Claude Code upstream overloaded; cooling down for {retry_secs}s"),
                retry_secs,
            ));
        }
        return Err(synthetic_429_seconds(
            &format!("Claude Code upstream {} for {retry_secs}s", cooldown.reason),
            retry_secs,
        ));
    }
    if let Some(reset_iso) = claude_code_rate_limited_until(account.quota_snapshot.as_ref(), now_ms, Some(model_id)) {
        return Err(synthetic_429(
            &format!("Claude Code upstream rate-limited until {reset_iso}"),
            &reset_iso,
            now_ms,
        ));
    }
    Ok(account)
}

/// A built Messages request with what its response needs afterwards.
struct PreparedMessages {
    request: OutboundHttpRequest,
    tool_cloak: Option<ToolCloakMap>,
    /// Absent for probes, helpers and subagents, which carry no continuity.
    ticket: Option<ContinuityTicket>,
}

fn build_messages_request(
    call: &MessagesCall,
    account: &ClaudeCodeAccountCredential,
    caches: &ClaudeCodeRuntimeCaches,
) -> Result<PreparedMessages> {
    let profile = caches.resolve_device_profile(&call.upstream.id, account);
    let mut headers = filter_inbound_headers(&call.headers);
    set_anthropic_beta(&mut headers, &call.request.anthropic_beta);
    let had_content_type = headers.has("content-type");
    let mut shaped = shape_claude_code_request(ClaudeCodeProfileInput {
        upstream_id: &call.upstream.id,
        model: &call.model,
        payload: call.request.payload.clone(),
        headers,
        anthropic_beta: &call.request.anthropic_beta,
        files: Some(&call.services.files),
        count_tokens: false,
        account_uuid: Some(&account.account_uuid),
        device_profile: Some(&profile),
        session_mask_id: None,
        first_party_oauth: true,
        cloak_tools: true,
    })?;
    if shaped.shaped {
        caches.observe_cc_headers(&call.upstream.id, &call.headers);
    }
    if shaped.shaped && !had_content_type {
        shaped.headers.set("content-type", "application/json");
    }
    if shaped.shaped {
        shaped.headers = reserve_authorization_slot(shaped.headers);
    }
    // Strip cross-provider `tool_use.signature` fields (e.g. Gemini/Antigravity
    // history) before signing CCH so Anthropic never rejects them with 400.
    strip_tool_use_signatures(&mut shaped.payload);
    // Continuity edits the billing tags, so it runs before the CCH signature
    // that covers them.
    let ticket = apply_turn_continuity(
        &mut shaped.payload,
        &mut shaped.headers,
        &TurnInput {
            store: &caches.continuity,
            upstream_id: &call.upstream.id,
            now_ms: call.services.repo.now_ms(),
            genuine_client: shaped.shaped,
        },
    );
    let mut body = streamed_with_model(&shaped.payload, &call.model.upstream_model_id)?;
    if !shaped.shaped
        && let HttpRequestBody::Json(payload) = &mut body
    {
        order_top_level_keys(payload);
    }
    let files = &call.services.files;
    sign_cch_in_body(&mut body, |payload| Ok(Unspiller::new(files).all(payload)?))?;
    Ok(PreparedMessages {
        request: OutboundHttpRequest {
            url: ANTHROPIC_MESSAGES_ENDPOINT.to_owned(),
            method: "POST",
            headers: shaped.headers,
            body,
        },
        tool_cloak: shaped.tool_cloak,
        ticket,
    })
}

fn build_count_tokens_request(
    call: &CountTokensCall,
    account: &ClaudeCodeAccountCredential,
    caches: &ClaudeCodeRuntimeCaches,
) -> Result<OutboundHttpRequest> {
    let profile = caches.resolve_device_profile(&call.upstream.id, account);
    let mut headers = filter_inbound_headers(&call.headers);
    set_anthropic_beta(&mut headers, &call.request.anthropic_beta);
    let had_content_type = headers.has("content-type");
    let mut shaped = shape_claude_code_request(ClaudeCodeProfileInput {
        upstream_id: &call.upstream.id,
        model: &call.model,
        payload: call.request.payload.clone(),
        headers,
        anthropic_beta: &call.request.anthropic_beta,
        files: Some(&call.services.files),
        count_tokens: true,
        account_uuid: Some(&account.account_uuid),
        device_profile: Some(&profile),
        session_mask_id: None,
        first_party_oauth: true,
        cloak_tools: false,
    })?;
    if shaped.shaped && !had_content_type {
        shaped.headers.set("content-type", "application/json");
    }
    if shaped.shaped {
        shaped.headers = reserve_authorization_slot(shaped.headers);
    }
    strip_tool_use_signatures(&mut shaped.payload);
    if let Some(obj) = shaped.payload.as_object_mut() {
        for field in COUNT_TOKENS_DISALLOWED_FIELDS {
            obj.shift_remove(*field);
        }
    }
    let body = with_model(&shaped.payload, &call.model.upstream_model_id)?;
    Ok(OutboundHttpRequest {
        url: ANTHROPIC_COUNT_TOKENS_ENDPOINT.to_owned(),
        method: "POST",
        headers: shaped.headers,
        body,
    })
}

async fn send_messages_with_lease(
    call: &MessagesCall,
    prepared: &PreparedMessages,
    lease: &AccessTokenLease,
) -> MessagesAnswer {
    let mut outbound = prepared.request.clone();
    // Fills the empty `Authorization` slot the profile reserved behind
    // `Accept`, so the wire keeps Claude Code's header order and casing.
    outbound
        .headers
        .set_secret("Authorization", format!("Bearer {}", lease.entry.token));
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    let outcome = match sent.outcome {
        Ok(framed) => {
            capture_quota(
                &call.services,
                &call.upstream.id,
                &call.model.upstream_model_id,
                &framed,
            );
            // A retry after a 401 reuses the same ticket: only the response
            // that completes commits, so the counters advance once.
            let commit = prepared.ticket.clone().map(|ticket| ContinuityCommit {
                ticket,
                repo: call.services.repo.clone(),
            });
            decode_framed_messages(
                &call.model.upstream_model_id,
                framed,
                prepared.tool_cloak.clone(),
                commit,
            )
            .await
        }
        Err(error) => Err(error),
    };
    Exchange {
        outcome,
        dial_started_at: sent.dial_started_at,
    }
}

async fn send_count_tokens_with_lease(
    call: &CountTokensCall,
    base: &OutboundHttpRequest,
    lease: &AccessTokenLease,
) -> CountTokensAnswer {
    let mut outbound = base.clone();
    outbound
        .headers
        .set_secret("Authorization", format!("Bearer {}", lease.entry.token));
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    let outcome = match sent.outcome {
        Ok(framed) => {
            capture_quota(
                &call.services,
                &call.upstream.id,
                &call.model.upstream_model_id,
                &framed,
            );
            decode_response::<AnthropicMessagesCountTokens>(&call.request, &call.model, framed)
        }
        Err(error) => Err(error),
    };
    Exchange {
        outcome,
        dial_started_at: sent.dial_started_at,
    }
}

async fn serve_messages(
    tokens: &AccessTokens,
    caches: &ClaudeCodeRuntimeCaches,
    call: &MessagesCall,
) -> MessagesAnswer {
    let account = match load_account(&call.services, caches, &call.upstream.id, &call.model.upstream_model_id).await {
        Ok(account) => account,
        Err(error) => return Exchange::undialed(error),
    };
    let prepared = match build_messages_request(call, &account, caches) {
        Ok(prepared) => prepared,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };

    let holder = Holder {
        upstream_id: call.upstream.id.clone(),
        repo: call.services.repo.clone(),
        fetcher: call.services.http.fetcher(&call.upstream),
    };

    let first_lease = match tokens.acquire(holder.clone(), false, Some(account)).await {
        Ok(lease) => lease,
        Err(error) => return Exchange::undialed(map_token_error(error)),
    };

    let first_answer = send_messages_with_lease(call, &prepared, &first_lease).await;

    let final_answer = if first_answer
        .outcome
        .as_ref()
        .err()
        .is_some_and(OperationError::is_unauthorized)
        && first_lease.token_kind == TokenKind::OAuth
        && !first_lease.freshly_minted
    {
        drop(first_answer);
        if let Err(error) = holder.invalidate(&first_lease.entry.token).await {
            return Exchange::undialed(OperationError::Internal(error));
        }
        let retry_lease = match tokens.acquire(holder, false, None).await {
            Ok(lease) => lease,
            Err(error) => return Exchange::undialed(map_token_error(error)),
        };
        send_messages_with_lease(call, &prepared, &retry_lease).await
    } else {
        first_answer
    };

    observe_error_side_effects(
        &call.services,
        caches,
        &call.upstream.id,
        &call.model.upstream_model_id,
        &final_answer,
    );
    final_answer
}

async fn serve_count_tokens(
    tokens: &AccessTokens,
    caches: &ClaudeCodeRuntimeCaches,
    call: &CountTokensCall,
) -> CountTokensAnswer {
    let account = match load_account(&call.services, caches, &call.upstream.id, &call.model.upstream_model_id).await {
        Ok(account) => account,
        Err(error) => return Exchange::undialed(error),
    };
    let prepared = match build_count_tokens_request(call, &account, caches) {
        Ok(prepared) => prepared,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };

    let holder = Holder {
        upstream_id: call.upstream.id.clone(),
        repo: call.services.repo.clone(),
        fetcher: call.services.http.fetcher(&call.upstream),
    };

    let first_lease = match tokens.acquire(holder.clone(), false, Some(account)).await {
        Ok(lease) => lease,
        Err(error) => return Exchange::undialed(map_token_error(error)),
    };

    let first_answer = send_count_tokens_with_lease(call, &prepared, &first_lease).await;

    let final_answer = if first_answer
        .outcome
        .as_ref()
        .err()
        .is_some_and(OperationError::is_unauthorized)
        && first_lease.token_kind == TokenKind::OAuth
        && !first_lease.freshly_minted
    {
        drop(first_answer);
        if let Err(error) = holder.invalidate(&first_lease.entry.token).await {
            return Exchange::undialed(OperationError::Internal(error));
        }
        let retry_lease = match tokens.acquire(holder, false, None).await {
            Ok(lease) => lease,
            Err(error) => return Exchange::undialed(map_token_error(error)),
        };
        send_count_tokens_with_lease(call, &prepared, &retry_lease).await
    } else {
        first_answer
    };

    observe_error_side_effects(
        &call.services,
        caches,
        &call.upstream.id,
        &call.model.upstream_model_id,
        &final_answer,
    );
    final_answer
}

/// `claudeCodePipelines`.
pub fn claude_code_pipelines(tokens: &Arc<AccessTokens>, caches: &Arc<ClaudeCodeRuntimeCaches>) -> UpstreamPipelines {
    let msg_tokens = tokens.clone();
    let msg_caches = caches.clone();
    let ct_tokens = tokens.clone();
    let ct_caches = caches.clone();
    UpstreamPipelines {
        anthropic_messages: Some(Arc::new(move |call: MessagesCall| {
            let tokens = msg_tokens.clone();
            let caches = msg_caches.clone();
            Box::pin(async move { serve_messages(&tokens, &caches, &call).await })
        })),
        anthropic_messages_count_tokens: Some(Arc::new(move |call: CountTokensCall| {
            let tokens = ct_tokens.clone();
            let caches = ct_caches.clone();
            Box::pin(async move { serve_count_tokens(&tokens, &caches, &call).await })
        })),
        ..UpstreamPipelines::default()
    }
}

#[cfg(test)]
mod tests {
    use floway_json::{ExternalBlobEncoding, ExternalBlobRef, LazyTextChunk, Text};
    use floway_platform::FileStore;
    use sha2::{Digest as _, Sha256};

    use super::*;

    const PLACEHOLDER: &str = "x-anthropic-billing-header: cc_version=2.1.358.5fd; cc_entrypoint=cli; cch=00000;";

    fn billing_text(payload: &Json) -> String {
        payload
            .get("system")
            .and_then(Json::as_array)
            .and_then(|system| system[0].get("text"))
            .and_then(Json::as_str)
            .unwrap()
            .to_owned()
    }

    fn digits(text: &str) -> &str {
        let start = text.find("cch=").unwrap() + 4;
        &text[start..start + 5]
    }

    fn payload_with_user_text(user: impl Into<Json>) -> Json {
        let user: Json = user.into();
        json!({
            "model": "claude-opus-5-6",
            "messages": json!([json!({ "role": "user", "content": user })]),
            "system": json!([json!({ "type": "text", "text": PLACEHOLDER })]),
        })
    }

    fn no_unspill(_: &Json) -> Result<Json> {
        anyhow::bail!("nothing is spilled in this payload")
    }

    #[test]
    fn signs_only_the_real_billing_block_even_when_a_message_quotes_a_full_header() {
        let quoted = "pasted: x-anthropic-billing-header: cc_version=2.1.1.abc; cc_entrypoint=cli; cch=00000;";
        let mut payload = payload_with_user_text(quoted);
        sign_cch_in_payload(&mut payload, no_unspill).unwrap();

        let signed = billing_text(&payload);
        assert_ne!(digits(&signed), "00000", "{signed}");
        let message = payload
            .get("messages")
            .and_then(Json::as_array)
            .and_then(|messages| messages[0].get("content"))
            .and_then(Json::as_str)
            .unwrap();
        assert_eq!(message, quoted, "the user's text is never rewritten");

        // The quoted text takes no part in locating the digits: the same real
        // block signs identically wherever the quote sits.
        let mut again = payload_with_user_text(quoted);
        sign_cch_in_payload(&mut again, no_unspill).unwrap();
        assert_eq!(billing_text(&again), signed);
        let mut other = payload_with_user_text("different text");
        sign_cch_in_payload(&mut other, no_unspill).unwrap();
        assert_ne!(billing_text(&other), signed);
    }

    #[test]
    fn a_genuine_clients_own_digits_do_not_change_the_signature() {
        let mut fresh = payload_with_user_text("hi");
        sign_cch_in_payload(&mut fresh, no_unspill).unwrap();
        let mut genuine = payload_with_user_text("hi");
        write_billing_cch(&mut genuine, "abcde").unwrap();
        sign_cch_in_payload(&mut genuine, no_unspill).unwrap();
        assert_eq!(billing_text(&genuine), billing_text(&fresh));
    }

    #[test]
    fn spilled_text_is_read_back_and_signed_not_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let files = FileStore::open(tmp.path()).unwrap();
        let blob_text = "a long pasted file ".repeat(64);
        files.put_blocking("blob-1", blob_text.as_bytes()).unwrap();
        let spilled = Text::from_chunks([
            LazyTextChunk::Inline("see: ".into()),
            LazyTextChunk::Blob(
                ExternalBlobRef {
                    file_key: "blob-1".to_owned(),
                    encoding: ExternalBlobEncoding::Utf8,
                    raw_byte_length: blob_text.len() as u64,
                    text_byte_length: blob_text.len() as u64,
                    json_escaped_byte_length: blob_text.len() as u64,
                    sha256: floway_json::encode_hex(&Sha256::digest(blob_text.as_bytes())),
                    text_hash: None,
                }
                .into(),
            ),
        ]);
        let mut payload = payload_with_user_text(Json::from(spilled));
        assert!(payload.contains_lazy_text());
        sign_cch_in_payload(&mut payload, |p| Ok(Unspiller::new(&files).all(p)?)).unwrap();
        assert_ne!(digits(&billing_text(&payload)), "00000");
        assert!(payload.contains_lazy_text(), "the body stays spilled for sending");

        // It equals the signature of the same request with the text inline.
        let mut inline = payload_with_user_text(format!("see: {blob_text}"));
        sign_cch_in_payload(&mut inline, no_unspill).unwrap();
        assert_eq!(billing_text(&payload), billing_text(&inline));
    }

    #[test]
    fn an_unreadable_spill_fails_instead_of_sending_an_unsigned_body() {
        let tmp = tempfile::tempdir().unwrap();
        let files = FileStore::open(tmp.path()).unwrap();
        let spilled = Text::from_chunks([LazyTextChunk::Blob(
            ExternalBlobRef {
                file_key: "missing".to_owned(),
                encoding: ExternalBlobEncoding::Utf8,
                raw_byte_length: 4,
                text_byte_length: 4,
                json_escaped_byte_length: 4,
                sha256: String::new(),
                text_hash: None,
            }
            .into(),
        )]);
        let mut payload = payload_with_user_text(Json::from(spilled));
        let error = sign_cch_in_payload(&mut payload, |p| Ok(Unspiller::new(&files).all(p)?)).unwrap_err();
        assert!(format!("{error:#}").contains("spilled text"), "{error:#}");
        assert_eq!(digits(&billing_text(&payload)), "00000");
    }

    #[test]
    fn requests_without_a_billing_block_are_left_alone() {
        let mut payload = json!({ "messages": json!([json!({ "role": "user", "content": "hi" })]) });
        let before = payload.clone();
        sign_cch_in_payload(&mut payload, no_unspill).unwrap();
        assert_eq!(payload, before);
    }
}
