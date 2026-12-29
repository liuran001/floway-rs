//! Port of `pipelines/lib/chat-completions.ts`, but for models that do not
//! stream.

use anyhow::{Context as _, Result};
use async_stream::stream;
use floway_json::{Json, ObjectExt as _, json, json_object};
use floway_protocols::common::HttpRequestBody;
use floway_protocols::openai_chat_completions::is_error_event;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::{send_built, streamed_with_model};
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::ops::{
    EventStream, OpenAIChatCompletions, OperationOk, OperationResult, UpstreamCall, decode_response,
};
use floway_upstream_runtime::send::{Exchange, FramedBody, FramedResponse, exchange};
use futures_util::StreamExt as _;

use super::run::parsed;

/// Llama Guard answers a request for a stream with an empty one, and one with
/// `stream_options` with HTTP 400, as of 2026-12-30. Of this server only.
fn streams(model: &str) -> bool {
    !model.contains("/llama-guard-")
}

/// `normalizeCloudflareChatMessages`. Models served through the legacy input
/// schema of Workers AI (`@cf/meta/llama-3.3-70b-instruct-fp8-fast` or
/// `@cf/openai/gpt-oss-120b`, for example) want every message to have content
/// and answer an assistant's tool calls without any with HTTP 400, code 5006
/// ("oneOf at '/' not met"), although OpenAI allows them. Every chat model
/// takes an empty string, which means the same.
/// <https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/>
/// <https://developers.cloudflare.com/workers-ai/models/llama-3.3-70b-instruct-fp8-fast/>
/// <https://platform.openai.com/docs/api-reference/chat/create#chat_create-messages>
fn state_assistant_content(payload: &Json) -> Json {
    let lacks_content = |message: &Json| {
        message.get("role").and_then(Json::as_str) == Some("assistant")
            && message.get("content").is_none_or(Json::is_null)
    };
    let mut payload = payload.clone();
    let messages = payload.as_object_mut().and_then(|payload| payload.get_mut("messages"));
    if let Some(messages) = messages.filter(|messages| {
        let messages = messages.as_array();
        messages.is_some_and(|messages| messages.iter().any(lacks_content))
    }) && let Some(messages) = messages.as_array_mut()
    {
        for message in messages.iter_mut().filter(|message| lacks_content(message)) {
            if let Some(message) = message.as_object_mut() {
                message.set("content", "");
            }
        }
    }
    payload
}

fn build(call: &UpstreamCall<OpenAIChatCompletions>) -> Result<OutboundHttpRequest> {
    let payload = state_assistant_content(&call.request);
    let model = &call.model.upstream_model_id;
    let body = if streams(model) {
        streamed_with_model(&payload, model)?
    } else {
        let mut body = payload.as_object().context("Expected a JSON object")?.clone();
        body.shift_remove("stream");
        body.shift_remove("stream_options");
        body.set("model", model.as_str());
        HttpRequestBody::Json(body.into())
    };
    let mut request = super::json_request(&call.upstream, "/v1/chat/completions", body)?;
    super::keep_session(&mut request, &call.upstream, model, &call.headers, &payload);
    Ok(request)
}

/// Fields of a delta that Workers AI sends as numbers when their text looks
/// like one: `@cf/meta/llama-3.3-70b-instruct-fp8-fast` answers "Count from 1
/// to 5." with `"delta":{"content":1}`. The text is the JSON of the number.
/// <https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/>
const DELTA_TEXT_FIELDS: [&str; 3] = ["content", "reasoning_content", "reasoning"];

/// `restoreScalarDeltaText`.
fn restore_scalar_delta_text(event: &mut Json) {
    let choices = event.as_object_mut().and_then(|event| event.get_mut("choices"));
    for choice in choices.and_then(Json::as_array_mut).into_iter().flatten() {
        let delta = choice.as_object_mut().and_then(|choice| choice.get_mut("delta"));
        let Some(delta) = delta.and_then(Json::as_object_mut) else {
            continue;
        };
        for field in DELTA_TEXT_FIELDS {
            if let Some(value @ (Json::Number(_) | Json::Bool(_))) = delta.get(field) {
                let text = value.stringify().expect("a number or boolean holds no spilled text");
                delta.set(field, text);
            }
        }
    }
}

/// The chunk that states the usage of a whole response, by the last chunk that
/// stated any.
fn usage_chunk(chunk: &Json, usage: Json) -> Json {
    let mut total = floway_json::JsonObject::new();
    for field in ["id", "object", "created", "model"] {
        if let Some(value) = chunk.get(field) {
            total.set(field, value.clone());
        }
    }
    total.set("choices", json!([]));
    total.set("usage", usage);
    total.into()
}

/// `decodeCloudflareChatCompletionsStream`. Workers AI states usage on every
/// chunk, whatever `stream_options` asks for: what that chunk added, and on a
/// last chunk the totals. Chunks of others state totals so far (OpenAI's
/// `include_usage`, vLLM's `continuous_usage_stats`), so only the last usage is
/// passed on, once, in a chunk of its own.
/// <https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/>
/// <https://platform.openai.com/docs/api-reference/chat/create#chat_create-stream_options>
fn normalized(mut events: EventStream) -> EventStream {
    Box::pin(stream! {
        let mut total = None;
        while let Some(event) = events.next().await {
            let mut event = match event {
                Ok(event) if !is_error_event(&event) => event,
                last => {
                    yield last;
                    return;
                }
            };
            restore_scalar_delta_text(&mut event);
            let usage = event.as_object_mut().and_then(|event| event.shift_remove("usage"));
            if let Some(usage) = usage.filter(|usage| !usage.is_null()) {
                total = Some(usage_chunk(&event, usage));
                if event.get("choices").and_then(Json::as_array).is_none_or(|choices| choices.is_empty()) {
                    continue;
                }
            }
            yield Ok(event);
        }
        if let Some(total) = total {
            yield Ok(total);
        }
    })
}

/// A complete answer as the one chunk of a stream.
fn as_chunk(answer: &Json) -> Option<Json> {
    let choices = answer.get("choices")?.as_array()?.iter().map(|choice| {
        Some(Json::from(json_object! {
            "index": choice.get("index")?,
            "delta": choice.get("message")?,
            "finish_reason"?: choice.get("finish_reason"),
        }))
    });
    let mut chunk = answer.as_object()?.clone();
    chunk.set("object", "chat.completion.chunk");
    chunk.set("choices", choices.collect::<Option<Vec<_>>>()?);
    Some(chunk.into())
}

/// Reads a complete answer as the stream it stands for. Anything else goes the
/// way of every upstream's answers.
fn decode(call: &UpstreamCall<OpenAIChatCompletions>, response: FramedResponse) -> OperationResult<EventStream> {
    let FramedResponse { mut head, body } = response;
    if head.is_success()
        && let FramedBody::Buffered(body) = &body
        && let Some(chunk) = parsed(body).as_ref().and_then(as_chunk)
    {
        head.headers.set("content-type", "text/event-stream");
        let body: EventStream = Box::pin(futures_util::stream::iter([Ok(chunk)]));
        return Ok(OperationOk { head, body });
    }
    decode_response::<OpenAIChatCompletions>(&call.request, &call.model, FramedResponse { head, body })
}

async fn send_unstreamed(call: &UpstreamCall<OpenAIChatCompletions>) -> Exchange<OperationOk<EventStream>> {
    let outbound = match build(call) {
        Ok(outbound) => outbound,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    Exchange {
        outcome: sent.outcome.and_then(|response| decode(call, response)),
        dial_started_at: sent.dial_started_at,
    }
}

pub async fn serve(call: &UpstreamCall<OpenAIChatCompletions>) -> Exchange<OperationOk<EventStream>> {
    let answer = if streams(&call.model.upstream_model_id) {
        send_built(call, &call.request, build(call)).await
    } else {
        send_unstreamed(call).await
    };
    Exchange {
        outcome: answer.outcome.map(|OperationOk { head, body }| OperationOk {
            head,
            body: normalized(body),
        }),
        dial_started_at: answer.dial_started_at,
    }
}
