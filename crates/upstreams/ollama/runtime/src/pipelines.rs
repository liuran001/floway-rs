//! Port of `upstreams/ollama/runtime/src/pipelines`.

use std::sync::Arc;

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::{Json, ObjectExt as _};
use floway_protocols::common::HttpRequestBody;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::{
    BuildRequest, over_http, responses_body, send_built_and, streamed_with_model, with_model,
};
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::ops::{self, Handler, ProtocolOp, ResponsesAction, UpstreamCall, UpstreamPipelines};
use floway_upstream_runtime::send::Exchange;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::UpstreamSnapshot;
use floway_upstream_shared::url::join_base_and_path;

use crate::KIND;
use crate::config::{OllamaUpstreamConfig, parse_ollama_upstream_config};
use crate::probes::Probes;

fn config_of(upstream: &UpstreamSnapshot) -> Result<Arc<OllamaUpstreamConfig>, ValidationError> {
    upstream.config(KIND, parse_ollama_upstream_config)
}

fn request(upstream: &UpstreamSnapshot, path: &str, body: HttpRequestBody) -> Result<OutboundHttpRequest> {
    let config = config_of(upstream)?;
    let mut headers = HttpHeaders::new();
    if let Some(key) = &config.api_key {
        headers.set_secret("authorization", format!("Bearer {key}"));
    }
    if matches!(body, HttpRequestBody::Json(_)) {
        headers.append("content-type", "application/json");
    }
    Ok(OutboundHttpRequest {
        url: join_base_and_path(&config.base_url, path),
        method: "POST",
        headers,
        body,
    })
}

/// `renameOutputCap`. Ollama reads only `max_tokens` and does not mind
/// `max_completion_tokens`.
/// <https://github.com/ollama/ollama/blob/9a4b136efefecb51b428d22e79b0f3d15769a1f8/openai/openai.go#L110-L125>
/// <https://github.com/ollama/ollama/blob/9a4b136efefecb51b428d22e79b0f3d15769a1f8/openai/openai.go#L753-L755>
fn rename_output_cap(payload: &Json) -> Json {
    let mut payload = payload.clone();
    if let Some(object) = payload.as_object_mut()
        && !object.contains_key("max_tokens")
        && let Some(cap) = object.shift_remove("max_completion_tokens")
    {
        object.set("max_tokens", cap);
    }
    payload
}

/// An operation over HTTP that counts against the account: once it is answered
/// or refused for its limits, the account is looked at.
fn billed<Op: ProtocolOp>(probes: &Arc<Probes>, build: BuildRequest<Op>) -> Option<Handler<Op>> {
    let probes = probes.clone();
    Some(Arc::new(move |call: UpstreamCall<Op>| {
        let probes = probes.clone();
        Box::pin(async move {
            let config = match config_of(&call.upstream) {
                Ok(config) => config,
                Err(error) => return Exchange::undialed(OperationError::Internal(error.into())),
            };
            send_built_and(&call, &call.request, build(&call, &call.request), |head| {
                if head.is_success() || head.status == 429 {
                    probes.arm(&call.upstream, config, &call.services);
                }
            })
            .await
        })
    }))
}

/// `ollamaPipelines`.
pub fn ollama_pipelines(probes: &Arc<Probes>) -> UpstreamPipelines {
    UpstreamPipelines {
        openai_chat_completions: billed::<ops::OpenAIChatCompletions>(probes, |call, payload| {
            let body = streamed_with_model(&rename_output_cap(payload), &call.model.upstream_model_id)?;
            request(&call.upstream, "/v1/chat/completions", body)
        }),
        openai_responses: billed::<ops::OpenAIResponses>(probes, |call, responses| {
            let path = match responses.action {
                ResponsesAction::Generate => "/v1/responses",
                ResponsesAction::Compact => "/v1/responses/compact",
            };
            let body = responses_body(responses, &call.model.upstream_model_id)?;
            request(&call.upstream, path, body)
        }),
        anthropic_messages: billed::<ops::AnthropicMessages>(probes, |call, messages| {
            let body = streamed_with_model(&messages.payload, &call.model.upstream_model_id)?;
            let mut outbound = request(&call.upstream, "/v1/messages", body)?;
            set_anthropic_beta(&mut outbound.headers, &messages.anthropic_beta);
            Ok(outbound)
        }),
        // Counting tokens costs nothing.
        anthropic_messages_count_tokens: over_http::<ops::AnthropicMessagesCountTokens>(|call, messages| {
            let body = with_model(&messages.payload, &call.model.upstream_model_id)?;
            let mut outbound = request(&call.upstream, "/v1/messages/count_tokens", body)?;
            set_anthropic_beta(&mut outbound.headers, &messages.anthropic_beta);
            Ok(outbound)
        }),
        openai_completions: billed::<ops::OpenAICompletions>(probes, |call, payload| {
            let body = with_model(payload, &call.model.upstream_model_id)?;
            request(&call.upstream, "/v1/completions", body)
        }),
        openai_embeddings: billed::<ops::OpenAIEmbeddings>(probes, |call, payload| {
            let body = with_model(payload, &call.model.upstream_model_id)?;
            request(&call.upstream, "/v1/embeddings", body)
        }),
        // https://github.com/ollama/ollama/blob/573386c35eac76124ffce571f4b0fefa0a7fe13c/server/routes.go#L1916-L1922
        // https://github.com/ollama/ollama/blob/573386c35eac76124ffce571f4b0fefa0a7fe13c/middleware/openai.go#L682-L789
        openai_audio_transcriptions: billed::<ops::OpenAIAudioTranscriptions>(probes, |call, transcription| {
            let body = transcription.serialize(Some(&call.model.upstream_model_id));
            request(&call.upstream, "/v1/audio/transcriptions", body)
        }),
        decision: billed::<ops::Decision>(probes, |call, decision| {
            let target = call.model.require_decision_target()?;
            let path = target.path.as_deref().unwrap_or(target.protocol.default_path());
            let body = decision.serialize(target.protocol, &call.model.upstream_model_id)?;
            request(&call.upstream, path, HttpRequestBody::Json(body.into()))
        }),
        ..UpstreamPipelines::default()
    }
}
