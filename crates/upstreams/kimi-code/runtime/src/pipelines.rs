//! Port of `model-selection.ts` and `pipelines` in
//! `upstreams/kimi-code/runtime/src`.
//!
//! Thinking and efforts are sent on as they are, since Kimi routes by them.
//! There is no `/responses/compact`.
//! <https://www.kimi.com/code/docs/en/kimi-code/models.html>

use std::sync::Arc;

use anyhow::{Context as _, Result};
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject, ObjectExt as _, json};
use floway_protocols::common::{FAST_SERVICE_TIER, HttpRequestBody, is_fast_service_tier};
use floway_protocols::openai_chat_completions::is_error_event;
use floway_upstream_runtime::compose::{send_built, send_built_and};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::ops::{
    self, EventStream, MessagesRequest, OperationOk, ProtocolOp, ResponsesAction, UpstreamCall, UpstreamPipelines,
};
use floway_upstream_runtime::probes::RunningProbes;
use floway_upstream_runtime::send::Exchange;
use floway_upstream_runtime::{OperationError, OutboundHttpRequest, ResponseHead};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::UpstreamSnapshot;
use futures_util::StreamExt as _;
use serde_json::Value;

use crate::KIND;
use crate::config::{KimiCodeUpstreamConfig, parse_kimi_code_upstream_config};
use crate::probes;

fn config_of(upstream: &UpstreamSnapshot) -> Result<Arc<KimiCodeUpstreamConfig>, ValidationError> {
    upstream.config(KIND, parse_kimi_code_upstream_config)
}

/// `selectKimiCodeModel`: the id to send, and whether it is the fast one.
fn select_lane(model: &UpstreamModel, is_fast: bool) -> Option<(&str, bool)> {
    let id = |key: &str| model.upstream_data.as_ref()?.get(key).and_then(Value::as_str);
    let fast = id("fastModelId").filter(|_| is_fast).map(|id| (id, true));
    fast.or_else(|| Some((id("standardModelId")?, false)))
}

fn use_lane<Op: ProtocolOp>(call: &mut UpstreamCall<Op>, is_fast: bool, field: &str) -> Result<(), String> {
    let model = &call.model;
    let Some((id, _)) = select_lane(model, is_fast) else {
        return Err(format!(
            "'{}' is only available with fast mode selected; set `{field}`.",
            model.id
        ));
    };
    let mut model = UpstreamModel::clone(model);
    model.upstream_model_id = id.to_owned();
    call.model = Arc::new(model);
    Ok(())
}

fn refused(error: Json) -> OperationError {
    OperationError::Protocol {
        head: ResponseHead {
            status: 400,
            headers: HttpHeaders::new(),
        },
        error,
    }
}

fn openai_refusal(message: &str) -> OperationError {
    refused(json!({ "error": json!({ "type": "invalid_request_error", "message": message }) }))
}

/// `kimiCodeSelectOpenAIModelStage`.
fn use_openai_lane<Op: ProtocolOp>(call: &mut UpstreamCall<Op>, is_fast: bool) -> Result<(), OperationError> {
    let field = format!("service_tier: \"{FAST_SERVICE_TIER}\"");
    use_lane(call, is_fast, &field).map_err(|message| openai_refusal(&message))
}

/// `kimiCodeSelectAnthropicModelStage`. Anthropic refuses fast requests to
/// models without such a mode, with one exception that it documents, while
/// OpenAI allows an answer at standard speed that says it had the tier.
/// <https://platform.claude.com/docs/en/build-with-claude/fast-mode>
/// <https://developers.openai.com/api/docs/guides/priority-processing>
fn use_anthropic_lane<Op: ProtocolOp>(call: &mut UpstreamCall<Op>, speed: Option<&str>) -> Result<(), OperationError> {
    let is_fast = speed == Some("fast");
    let chosen = if is_fast && !select_lane(&call.model, true).is_some_and(|(_, is_fast)| is_fast) {
        Err(format!(
            "'{}' does not support fast mode; omit `speed` or set `speed: \"standard\"`.",
            call.model.id
        ))
    } else {
        use_lane(call, is_fast, "speed: \"fast\"")
    };
    chosen.map_err(|message| {
        refused(json!({
            "type": "error",
            "error": json!({ "type": "invalid_request_error", "message": message }),
        }))
    })
}

/// Kimi asks clients not to pose as others by their `User-Agent`.
/// <https://www.kimi.com/code/docs/en/>
fn request(upstream: &UpstreamSnapshot, path: &str, body: JsonObject) -> Result<OutboundHttpRequest> {
    let config = config_of(upstream)?;
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {}", config.api_key));
    headers.append("content-type", "application/json");
    Ok(OutboundHttpRequest {
        url: config.url(path),
        method: "POST",
        headers,
        body: HttpRequestBody::Json(body.into()),
    })
}

fn object(payload: &Json) -> Result<&JsonObject> {
    payload.as_object().context("Expected a JSON object")
}

type Streamed = Exchange<OperationOk<EventStream>>;

/// Sends what counts against the account, and has the account looked at.
async fn send_billed<Op: ProtocolOp<Response = EventStream>>(
    running: &Arc<RunningProbes>,
    call: &UpstreamCall<Op>,
    built: Result<OutboundHttpRequest>,
) -> Streamed {
    let config = match config_of(&call.upstream) {
        Ok(config) => config,
        Err(error) => return Exchange::undialed(OperationError::Internal(error.into())),
    };
    send_built_and(call, &call.request, built, |head| {
        probes::arm(running, &call.upstream, config, &call.services, head);
    })
    .await
}

fn map_events(answer: Streamed, map: impl Fn(&mut Json) + Send + 'static) -> Streamed {
    let mapped = |OperationOk { head, body }: OperationOk<EventStream>| {
        let events = body.map(move |event| {
            event.map(|mut event| {
                map(&mut event);
                event
            })
        });
        OperationOk {
            head,
            body: Box::pin(events) as EventStream,
        }
    };
    Exchange {
        outcome: answer.outcome.map(mapped),
        dial_started_at: answer.dial_started_at,
    }
}

/// `object[key] = { ...object[key], [field]: value }`.
fn state_within(object: &mut JsonObject, key: &str, field: &str, value: &str) {
    let mut inner = object.get(key).and_then(Json::as_object).cloned().unwrap_or_default();
    inner.set(field, value);
    object.set(key, inner);
}

/// A request to an endpoint of OpenAI's by the lane that its service tier
/// chooses. Kimi takes `priority` and refuses `fast`, and does not tell which
/// tier a response had, so `mark` states the lane it was sent to.
/// <https://www.kimi.com/code/docs/en/kimi-code/models.html>
/// <https://developers.openai.com/api/docs/guides/priority-processing>
async fn serve_openai<Op: ProtocolOp<Response = EventStream>>(
    running: &Arc<RunningProbes>,
    mut call: UpstreamCall<Op>,
    payload: fn(&Op::Request) -> &Json,
    path: &str,
    mark: fn(&mut Json, &'static str),
) -> Streamed {
    let tier = payload(&call.request).get("service_tier").and_then(Json::as_str);
    let is_fast = is_fast_service_tier(tier);
    let is_served_fast = select_lane(&call.model, true).is_some_and(|(_, is_fast)| is_fast);
    let tier = if is_served_fast { FAST_SERVICE_TIER } else { "default" };
    if let Err(error) = use_openai_lane(&mut call, is_fast) {
        return Exchange::undialed(error);
    }
    let build = || {
        let mut body = object(payload(&call.request))?.clone();
        if is_fast {
            body.set("service_tier", tier);
        }
        body.set("model", call.model.upstream_model_id.as_str());
        body.set("stream", true);
        request(&call.upstream, path, body)
    };
    let answer = send_billed(running, &call, build()).await;
    if !is_fast {
        return answer;
    }
    map_events(answer, move |event| mark(event, tier))
}

/// `kimiCodeMessagesWireBody`: without a speed, which the lane stands for.
fn messages_body(call: &UpstreamCall<impl ProtocolOp>, payload: &Json) -> Result<JsonObject> {
    let mut body = object(payload)?.clone();
    if matches!(speed(payload), Some("fast" | "standard")) {
        body.shift_remove("speed");
    }
    body.set("model", call.model.upstream_model_id.as_str());
    Ok(body)
}

fn speed(payload: &Json) -> Option<&str> {
    payload.get("speed").and_then(Json::as_str)
}

fn messages_request(
    call: &UpstreamCall<impl ProtocolOp>,
    messages: &MessagesRequest,
    path: &str,
    is_streamed: bool,
) -> Result<OutboundHttpRequest> {
    let mut body = messages_body(call, &messages.payload)?;
    if is_streamed {
        body.set("stream", true);
    }
    let mut outbound = request(&call.upstream, path, body)?;
    set_anthropic_beta(&mut outbound.headers, &messages.anthropic_beta);
    Ok(outbound)
}

/// Kimi does not tell the speed of a message, so the start states the one asked
/// for, by `kimiCodeMapAnthropicMessagesStreamStage`.
/// <https://www.kimi.com/code/docs/en/kimi-code/models.html>
/// <https://platform.claude.com/docs/en/build-with-claude/fast-mode>
async fn serve_messages(running: &Arc<RunningProbes>, mut call: UpstreamCall<ops::AnthropicMessages>) -> Streamed {
    let speed = speed(&call.request.payload).map(str::to_owned);
    if let Err(error) = use_anthropic_lane(&mut call, speed.as_deref()) {
        return Exchange::undialed(error);
    }
    let built = messages_request(&call, &call.request, "/messages", true);
    let answer = send_billed(running, &call, built).await;
    let Some(speed) = speed.filter(|speed| matches!(speed.as_str(), "fast" | "standard")) else {
        return answer;
    };
    map_events(answer, move |event| {
        let is_start = event.get("type").and_then(Json::as_str) == Some("message_start");
        let message = event.as_object_mut().filter(|_| is_start);
        if let Some(message) = message.and_then(|event| event.get_mut("message")?.as_object_mut()) {
            state_within(message, "usage", "speed", &speed);
        }
    })
}

/// `kimiCodePipelines`.
pub fn kimi_code_pipelines() -> UpstreamPipelines {
    let running = Arc::new(RunningProbes::default());
    let (chat, responses, messages) = (running.clone(), running.clone(), running);
    UpstreamPipelines {
        openai_chat_completions: Some(Arc::new(move |call: UpstreamCall<ops::OpenAIChatCompletions>| {
            let running = chat.clone();
            Box::pin(async move {
                let mark = |event: &mut Json, tier: &str| {
                    if !is_error_event(event)
                        && let Some(event) = event.as_object_mut()
                    {
                        event.set("service_tier", tier);
                    }
                };
                serve_openai(&running, call, |payload| payload, "/chat/completions", mark).await
            })
        })),
        openai_responses: Some(Arc::new(move |call: UpstreamCall<ops::OpenAIResponses>| {
            let running = responses.clone();
            Box::pin(async move {
                if call.request.action == ResponsesAction::Compact {
                    let message = "Upstream kind 'kimi-code' does not support native OpenAI Responses compaction.";
                    return Exchange::undialed(openai_refusal(message));
                }
                let mark = |event: &mut Json, tier: &str| {
                    if let Some(event) = event.as_object_mut().filter(|event| event.contains_key("response")) {
                        state_within(event, "response", "service_tier", tier);
                    }
                };
                serve_openai(&running, call, |request| &request.payload, "/responses", mark).await
            })
        })),
        anthropic_messages: Some(Arc::new(move |call: UpstreamCall<ops::AnthropicMessages>| {
            let running = messages.clone();
            Box::pin(async move { serve_messages(&running, call).await })
        })),
        // Counting tokens costs nothing.
        anthropic_messages_count_tokens: Some(Arc::new(|mut call: UpstreamCall<ops::AnthropicMessagesCountTokens>| {
            Box::pin(async move {
                let speed = speed(&call.request.payload).map(str::to_owned);
                if let Err(error) = use_anthropic_lane(&mut call, speed.as_deref()) {
                    return Exchange::undialed(error);
                }
                let built = messages_request(&call, &call.request, "/messages/count_tokens", false);
                send_built(&call, &call.request, built).await
            })
        })),
        ..UpstreamPipelines::default()
    }
}
