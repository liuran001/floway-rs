//! Data-plane Anthropic Messages pipeline for Claude Code subscription
//! upstreams. Port of `upstreams/claude-code/runtime/src/pipelines`.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::{Context as _, Error, Result};
use async_stream::stream;
use floway_http::HttpHeaders;
use floway_json::date;
use floway_json::string::truncated;
use floway_json::{Json, json};
use floway_protocols::anthropic_messages::MessagesDecoder;
use floway_protocols::common::{BufferedHttpBody, Decoded, SseReadable, StreamDecoder};
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::client_profiles::claude_code::{
    ClaudeCodeProfileInput, is_allowed_claude_code_inbound_header,
};
use floway_upstream_runtime::compose::streamed_with_model;
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::oauth::find_error;
use floway_upstream_runtime::ops::{
    AnthropicMessages, EventStream, OperationOk, UpstreamCall, UpstreamPipelines, decode_error_body,
};
use floway_upstream_runtime::send::{Exchange, FramedBody, FramedResponse, SseStream, exchange};
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, UpstreamServices, record_upstream_metrics};
use floway_upstream_runtime::{OperationError, OutboundHttpRequest, ResponseHead, UpstreamContractError};
use futures_util::StreamExt as _;
use serde_json::{Value, json as serde_json};

use crate::access_token::{AccessTokenLease, AccessTokens, Holder};
use crate::auth::oauth::SessionTerminatedError;
use crate::client_profile::shape_claude_code_request;
use crate::constants::ANTHROPIC_MESSAGES_ENDPOINT;
use crate::quota::{ClaudeCodeQuotaSnapshot, claude_code_rate_limited_until, parse_claude_code_quota_headers};
use crate::state::{
    AccountHealth, ClaudeCodeAccountCredential, ClaudeCodeQuotaSnapshotEntry, TokenKind, claude_code_quota_metrics,
    read_claude_code_upstream_state, replace_sole_account,
};
use crate::terminal_sentinel::detect_terminal_sentinel;

type MessagesCall = UpstreamCall<AnthropicMessages>;
type Answer = Exchange<OperationOk<EventStream>>;

const STREAM_DIAGNOSTIC_FRAME_LIMIT: usize = 3;
const STREAM_DIAGNOSTIC_FRAME_DATA_CHARS: usize = 256;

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

fn synthetic_429(message: &str, retry_at_iso: &str, now_ms: i64) -> OperationError {
    let retry_after_seconds = date::parse(retry_at_iso)
        .map(|reset_ms| ((reset_ms - now_ms) as f64 / 1000.0).ceil().max(0.0) as u64)
        .unwrap_or(0);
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

fn decode_claude_code_stream(mut frames: SseStream, model_id: String, head: &ResponseHead) -> EventStream {
    let request_id = head.headers.get("request-id").map(str::to_owned);
    let cf_ray = head.headers.get("cf-ray").map(str::to_owned);
    let trace_response = head.headers.get("traceresponse").map(str::to_owned);

    Box::pin(stream! {
        let mut decoder = MessagesDecoder;
        let mut raw_sse_frame_count: usize = 0;
        let mut raw_sse_frames: VecDeque<Value> = VecDeque::with_capacity(STREAM_DIAGNOSTIC_FRAME_LIMIT + 1);
        let mut terminal_event: Option<&'static str> = None;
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
                Ok(Decoded::Event(event)) => {
                    if event.get("type").and_then(Json::as_str) == Some("message_stop") {
                        terminal_event = Some("message_stop");
                    } else if event.get("type").and_then(Json::as_str) == Some("error") {
                        terminal_event = Some("error");
                    }
                    yield Ok(event);
                }
                Ok(Decoded::Last(event)) => {
                    if event.get("type").and_then(Json::as_str) == Some("message_stop") {
                        terminal_event = Some("message_stop");
                    } else if event.get("type").and_then(Json::as_str) == Some("error") {
                        terminal_event = Some("error");
                    }
                    frames.finish();
                    yield Ok(event);
                    break;
                }
                Ok(Decoded::Rest(events)) => {
                    frames.finish();
                    for event in events {
                        if event.get("type").and_then(Json::as_str) == Some("message_stop") {
                            terminal_event = Some("message_stop");
                        } else if event.get("type").and_then(Json::as_str) == Some("error") {
                            terminal_event = Some("error");
                        }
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

fn decode_framed_messages(
    model_id: &str,
    response: FramedResponse,
) -> Result<OperationOk<EventStream>, OperationError> {
    let FramedResponse { head, body } = response;
    if !head.is_success()
        && let FramedBody::Buffered(body) = body
    {
        return Err(decode_error_body::<AnthropicMessages>(head, body));
    }
    match body {
        FramedBody::Sse(frames) => {
            let stream = decode_claude_code_stream(frames, model_id.to_owned(), &head);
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

fn capture_quota(services: &UpstreamServices, upstream_id: &str, model_id: &str, framed: &FramedResponse) {
    let should_capture = framed.head.is_success() || framed.head.status == 429;
    if !should_capture {
        return;
    }
    let snapshot = parse_claude_code_quota_headers(&framed.head.headers);
    if snapshot.raw.is_empty() {
        return;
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

fn observe_terminal_sentinel(services: &UpstreamServices, upstream_id: &str, answer: &Answer) {
    let Err(error) = &answer.outcome else {
        return;
    };
    let status = match error {
        OperationError::Protocol { head, .. } | OperationError::Raw { head, .. }
            if head.status == 400 || head.status == 403 =>
        {
            head.status
        }
        _ => return,
    };
    let Some(body_text) = extract_error_body_text(error) else {
        return;
    };
    let Some(sentinel) = detect_terminal_sentinel(status, &body_text) else {
        return;
    };
    tracing::warn!(
        upstream_id,
        upstream_status = status,
        reason = sentinel.reason,
        "claude_code_terminal_sentinel_detected"
    );
    let repo = services.repo.clone();
    let upstream_id = upstream_id.to_owned();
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

async fn load_account(call: &MessagesCall) -> Result<ClaudeCodeAccountCredential, OperationError> {
    let read = async || -> Result<ClaudeCodeAccountCredential> {
        let id = &call.upstream.id;
        let stored = call.services.repo.get_by_id(id).await?;
        let (record, _) = stored.with_context(|| format!("Claude Code upstream {id} disappeared mid-request"))?;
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
    let now_ms = call.services.repo.now_ms();
    if let Some(reset_iso) = claude_code_rate_limited_until(
        account.quota_snapshot.as_ref(),
        now_ms,
        Some(&call.model.upstream_model_id),
    ) {
        return Err(synthetic_429(
            &format!("Claude Code upstream rate-limited until {reset_iso}"),
            &reset_iso,
            now_ms,
        ));
    }
    Ok(account)
}

fn build_request(call: &MessagesCall) -> Result<OutboundHttpRequest> {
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
    })?;
    if shaped.shaped && !had_content_type {
        shaped.headers.set("content-type", "application/json");
    }
    let body = streamed_with_model(&shaped.payload, &call.model.upstream_model_id)?;
    Ok(OutboundHttpRequest {
        url: ANTHROPIC_MESSAGES_ENDPOINT.to_owned(),
        method: "POST",
        headers: shaped.headers,
        body,
    })
}

async fn send_with_lease(call: &MessagesCall, base: &OutboundHttpRequest, lease: &AccessTokenLease) -> Answer {
    let mut outbound = base.clone();
    outbound
        .headers
        .set_secret("authorization", format!("Bearer {}", lease.entry.token));
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    let outcome = match sent.outcome {
        Ok(framed) => {
            capture_quota(
                &call.services,
                &call.upstream.id,
                &call.model.upstream_model_id,
                &framed,
            );
            decode_framed_messages(&call.model.upstream_model_id, framed)
        }
        Err(error) => Err(error),
    };
    Exchange {
        outcome,
        dial_started_at: sent.dial_started_at,
    }
}

async fn serve_messages(tokens: &AccessTokens, call: &MessagesCall) -> Answer {
    let account = match load_account(call).await {
        Ok(account) => account,
        Err(error) => return Exchange::undialed(error),
    };
    let prepared = match build_request(call) {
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

    let first_answer = send_with_lease(call, &prepared, &first_lease).await;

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
        send_with_lease(call, &prepared, &retry_lease).await
    } else {
        first_answer
    };

    observe_terminal_sentinel(&call.services, &call.upstream.id, &final_answer);
    final_answer
}

/// `claudeCodePipelines`.
pub fn claude_code_pipelines(tokens: &Arc<AccessTokens>) -> UpstreamPipelines {
    let tokens = tokens.clone();
    UpstreamPipelines {
        anthropic_messages: Some(Arc::new(move |call: MessagesCall| {
            let tokens = tokens.clone();
            Box::pin(async move { serve_messages(&tokens, &call).await })
        })),
        ..UpstreamPipelines::default()
    }
}
