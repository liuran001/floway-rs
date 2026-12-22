//! Messages with the subscription of an account. Port of
//! `upstreams/claude-code/runtime/src/pipelines` and `detection.ts`.
//!
//! What a client asks is sent on as it is, with its own headers. The TypeScript
//! makes requests of other clients look like ones of Claude Code: it adds the
//! block that states the billing, prompts, a made up device and session, and
//! the headers of the command line. That is not ported, on purpose; see
//! `docs/compat-contract.md`. Anthropic sees which client asks, and decides how
//! it is billed.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

use anyhow::{Context as _, Error, Result};
use floway_http::HttpHeaders;
use floway_json::date::iso_string;
use floway_json::{Json, json, parse};
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::compose::{send_built_and, streamed_with_model};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::oauth::{OAuthTokenResolution, find_error};
use floway_upstream_runtime::ops::{self, EventStream, OperationOk, UpstreamCall, UpstreamPipelines};
use floway_upstream_runtime::send::Exchange;
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, record_upstream_metrics};
use floway_upstream_runtime::{OperationError, OutboundHttpRequest, ResponseHead};
use futures_util::StreamExt as _;
use serde_json::Value;

use crate::access_token::{AccessTokens, Token};
use crate::auth::oauth::{SessionTerminatedError, snippet};
use crate::quota::{parse_quota_headers, quota_metrics, rate_limited_until};
use crate::state::Account;

const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages?beta=true";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Without it Anthropic refuses the tokens of OAuth.
/// <https://github.com/Wei-Shaw/sub2api/blob/main/backend/internal/repository/claude_usage_service.go>
pub const OAUTH_BETA: &str = "oauth-2025-04-20";

/// Which headers of a client are sent on.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_service.go#L421-L444>
const PASSED_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "anthropic-dangerous-direct-browser-access",
    "anthropic-version",
    "content-type",
    "sec-fetch-mode",
    "user-agent",
    "x-app",
    "x-claude-code-session-id",
    "x-client-request-id",
];
/// `ALLOWED_STAINLESS_HEADER_RE`: what Anthropic's own libraries state.
const PASSED_STAINLESS_HEADERS: &[&str] = &[
    "retry-count",
    "timeout",
    "lang",
    "package-version",
    "os",
    "arch",
    "runtime",
    "runtime-version",
    "helper-method",
];

fn is_passed(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    PASSED_HEADERS.contains(&name.as_str())
        || name
            .strip_prefix("x-stainless-")
            .is_some_and(|name| PASSED_STAINLESS_HEADERS.contains(&name))
}

type Call = UpstreamCall<ops::AnthropicMessages>;
type Answer = Exchange<OperationOk<EventStream>>;

/// `claudeCodeAnthropicMessagesBuildHttpRequestStage`, but for the
/// authorization.
fn request(call: &Call) -> Result<OutboundHttpRequest> {
    let mut headers = HttpHeaders::clone(&call.headers);
    headers.retain(is_passed);
    let mut beta = call.request.anthropic_beta.clone();
    if !beta.iter().any(|flag| flag == OAUTH_BETA) {
        beta.push(OAUTH_BETA.to_owned());
    }
    set_anthropic_beta(&mut headers, &beta);
    if !headers.has("anthropic-version") {
        headers.set("anthropic-version", ANTHROPIC_VERSION);
    }
    if !headers.has("content-type") {
        headers.set("content-type", "application/json");
    }
    Ok(OutboundHttpRequest {
        url: MESSAGES_URL.to_owned(),
        method: "POST",
        headers,
        body: streamed_with_model(&call.request.payload, &call.model.upstream_model_id)?,
    })
}

fn refusal(status: u16, kind: &str, message: &str) -> OperationError {
    OperationError::Protocol {
        head: ResponseHead {
            status,
            headers: HttpHeaders::new(),
        },
        error: json!({ "type": "error", "error": json!({ "type": kind, "message": message }) }),
    }
}

/// `claudeCodeSynthetic503`.
fn unavailable(message: &str) -> OperationError {
    refusal(503, "claude_code_upstream_unavailable", message)
}

/// `claudeCodeLoadAccountStage`: the account, unless it is known that it would
/// not serve the request.
async fn load_account(call: &Call) -> Result<Account, OperationError> {
    let id = &call.upstream.id;
    let repo = &call.services.repo;
    let stored = repo.get_by_id(id).await;
    let stored =
        stored.and_then(|stored| stored.with_context(|| format!("Claude Code upstream {id} disappeared mid-request")));
    let (record, _) = stored.map_err(OperationError::Internal)?;
    let account = Account::read(&record.state).map_err(|error| OperationError::Internal(error.into()))?;
    if !account.is_active() {
        let message = format!("Claude Code account is {}: {}", account.health(), account.message());
        return Err(unavailable(&message));
    }
    let now = repo.now_ms();
    if let Some((reset, until)) = rate_limited_until(&account, now, &call.model.upstream_model_id) {
        let message = format!("Claude Code upstream rate-limited until {reset}");
        let mut limited = refusal(429, "rate_limit_error", &message);
        if let OperationError::Protocol { head, .. } = &mut limited {
            let seconds = ((until - now).max(0) + 999) / 1000;
            head.headers.append("retry-after", seconds.to_string());
        }
        return Err(limited);
    }
    Ok(account)
}

fn token_failure(error: Error) -> OperationError {
    match find_error::<SessionTerminatedError>(&error) {
        Some(ended) => unavailable(&format!("Claude Code refresh failed: {}", ended.message)),
        None => OperationError::from_token_failure(error),
    }
}

/// `claudeCodeCaptureQuotaStage`: keeps what a success or a 429 tells of the
/// quota.
fn capture_quota(call: &Call, head: &ResponseHead) {
    if !(head.is_success() || head.status == 429) {
        return;
    }
    let Some(snapshot) = parse_quota_headers(&head.headers) else {
        return;
    };
    let (id, model) = (call.upstream.id.clone(), call.model.upstream_model_id.clone());
    let repo = call.services.repo.clone();
    call.services.background.spawn(async move {
        if let Err(error) = persist_quota(&*repo, &id, &model, snapshot).await {
            tracing::warn!("Claude Code quota snapshot persistence failed upstream_id={id} model={model}: {error:#}");
        }
    });
}

async fn persist_quota(repo: &dyn UpstreamRuntimeRepo, id: &str, model: &str, snapshot: Value) -> Result<()> {
    let fetched_at = repo.now_ms();
    let entry = serde_json::json!({ "fetchedAt": fetched_at, "modelId": model, "data": snapshot });
    let keep = move |current: Value, _| {
        let mut account = Account::read(&current)?;
        account.set("quotaSnapshot", entry.clone());
        Ok(account.into_state())
    };
    repo.save_state(id, Box::new(keep)).await?;
    record_upstream_metrics(repo, id, &quota_metrics(&snapshot), fetched_at).await
}

/// `detectClaudeCodeTerminalSentinel`: why an account is of no use any more,
/// if the refusal says so. Neither another token nor another import helps.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/ratelimit_service.go#L208-L214>
fn terminal_refusal(error: &OperationError) -> Option<(&'static str, String)> {
    let (head, body) = match error {
        OperationError::Protocol { head, error } => (head, error.clone()),
        OperationError::Raw { head, body } if matches!(head.status, 400 | 403) => match body {
            BufferedHttpBody::Json(body) => (head, body.clone()),
            other => {
                let text = body_snippet(other);
                let Ok(body) = parse(&text) else {
                    tracing::warn!(
                        "claude_code_unparseable_error_body status={} body_snippet={:?}",
                        head.status,
                        snippet(&text)
                    );
                    return None;
                };
                (head, body)
            }
        },
        _ => return None,
    };
    let error = body.get("error")?;
    let kind = error.get("type")?.as_str()?;
    let message = error.get("message")?.as_str()?;
    let says = |text: &str| message.to_lowercase().contains(text);
    let (reason, what) = match (head.status, kind) {
        (400, "invalid_request_error") if says("organization has been disabled") => {
            ("org_disabled_400_sentinel", "Organization disabled by Anthropic")
        }
        (403, "permission_error") if says("oauth authentication is currently not allowed") => {
            ("org_banned_403_sentinel", "Organization banned from OAuth by Anthropic")
        }
        _ => return None,
    };
    let message = format!("{what} — re-import will not recover; contact support: {message}");
    Some((reason, message))
}

/// `claudeCodeObserveTerminalSentinelStage`. It is waited for, unlike in the
/// TypeScript, so that no other attempt of the request asks the account again.
async fn end_account(call: &Call, (reason, message): (&'static str, String)) {
    let (id, repo) = (&call.upstream.id, &call.services.repo);
    let at = iso_string(repo.now_ms());
    let own_message = message.clone();
    // What ended the account first is kept.
    let end = move |current: Value, _| {
        let mut account = Account::read(&current)?;
        if account.is_active() {
            account.end(&own_message, &at);
        }
        Ok(account.into_state())
    };
    match repo.save_state(id, Box::new(end)).await {
        Ok(()) => tracing::warn!(
            "claude_code_account_state_flip upstream_id={id} to_state=refresh_failed reason={reason} \
             message={message:?}"
        ),
        Err(error) => tracing::warn!(
            "Claude Code terminal sentinel state flip failed upstream_id={id} reason={reason}: {error:#}"
        ),
    }
}

/// `decodeClaudeCodeAnthropicMessagesStream`: reports streams that end without
/// `message_stop` or `error`, unless it was the client who left.
fn watched(ok: OperationOk<EventStream>, model: &str) -> OperationOk<EventStream> {
    let OperationOk { head, body } = ok;
    let header = |name: &str| head.headers.get(name).unwrap_or("null").to_owned();
    let about = format!(
        "claude_code_messages_stream_incomplete model={model} request_id={} cf_ray={} trace_response={}",
        header("request-id"),
        header("cf-ray"),
        header("traceresponse"),
    );
    let is_over = Arc::new(AtomicBool::new(false));
    let (over, own_about) = (is_over.clone(), about.clone());
    let events = body.inspect(move |event| match event {
        Ok(event) => {
            if matches!(event.get("type").and_then(Json::as_str), Some("message_stop" | "error")) {
                over.store(true, Ordering::Relaxed);
            }
        }
        Err(error) => {
            over.store(true, Ordering::Relaxed);
            tracing::warn!("{own_about} error={:?}", error.to_string());
        }
    });
    let end = futures_util::stream::poll_fn(move |_| {
        if !is_over.swap(true, Ordering::Relaxed) {
            tracing::warn!("{about}");
        }
        Poll::Ready(None)
    });
    OperationOk {
        head,
        body: Pin::from(Box::new(events.chain(end))) as EventStream,
    }
}

/// `claudeCodeAuthenticateRequestStage`: sends the request with an access
/// token, and once more with a new one if a kept one of OAuth was refused.
async fn serve(tokens: &AccessTokens, call: &Call) -> Answer {
    let account = match load_account(call).await {
        Ok(account) => account,
        Err(error) => return Exchange::undialed(error),
    };
    let built = match request(call) {
        Ok(built) => built,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let (services, id) = (&call.services, call.upstream.id.as_str());
    let mut known = Some(account);
    loop {
        let is_retry = known.is_none();
        // Tokens are asked for outside of the request's record, as they are
        // secrets.
        let fetcher = services.http.fetcher(&call.upstream);
        let lease = tokens
            .acquire(id, services.repo.clone(), fetcher, false, known.take())
            .await;
        let OAuthTokenResolution { entry, freshly_minted } = match lease {
            Ok(lease) => lease,
            Err(error) => return Exchange::undialed(token_failure(error)),
        };
        let Token { entry, is_oauth } = entry;
        let mut outbound = built.clone();
        let bearer = format!("Bearer {}", entry.token);
        outbound.headers.set_secret("authorization", bearer);
        let answer = send_built_and(call, &call.request, Ok(outbound), |head| capture_quota(call, head)).await;
        let refusal = answer.outcome.as_ref().err().and_then(terminal_refusal);
        if let Some(refusal) = refusal {
            end_account(call, refusal).await;
        }
        let is_unauthorized = matches!(&answer.outcome, Err(error) if error.is_unauthorized());
        if !is_unauthorized || !is_oauth || freshly_minted || is_retry {
            return Exchange {
                outcome: answer.outcome.map(|ok| watched(ok, &call.model.upstream_model_id)),
                dial_started_at: answer.dial_started_at,
            };
        }
        if let Err(error) = AccessTokens::invalidate(id, &entry.token, &*services.repo).await {
            return Exchange::undialed(OperationError::Internal(error));
        }
    }
}

/// `claudeCodePipelines`. A subscription serves nothing but Messages.
pub fn claude_code_pipelines(tokens: Arc<AccessTokens>) -> UpstreamPipelines {
    UpstreamPipelines {
        anthropic_messages: Some(Arc::new(move |call: Call| {
            let tokens = tokens.clone();
            Box::pin(async move { serve(&tokens, &call).await })
        })),
        ..UpstreamPipelines::default()
    }
}
