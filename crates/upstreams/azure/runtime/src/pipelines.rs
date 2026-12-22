//! Port of `upstreams/azure/runtime/src/pipelines`.

use std::sync::Arc;

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_protocols::common::HttpRequestBody;
use floway_protocols::openai_responses::fill_empty_namespace_descriptions;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::{
    ResponsesHome, ResponsesRoute, over_http, responses_body, responses_message, streamed_with_model, with_model,
};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::ops::{self, ProtocolOp, ResponsesAction, UpstreamCall, UpstreamPipelines};
use floway_upstream_runtime::responses_turn::ResponsesTurn;
use floway_upstream_runtime::web_socket::to_web_socket_url;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::options::ResponsesStore;
use floway_upstream_shared::record::UpstreamSnapshot;

use crate::endpoint::{anthropic_base_url, openai_v1_url, resource_root_url, transcription_url};
use crate::{AzureUpstreamConfig, KIND, parse_azure_upstream_config};

/// How long Azure OpenAI keeps responses.
/// <https://learn.microsoft.com/en-us/azure/ai-foundry/openai/how-to/responses>
const RESPONSES_RETENTION_SECONDS: i64 = 30 * 24 * 60 * 60;

/// <https://docs.anthropic.com/en/api/versioning>
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Azure has its image endpoints in preview only.
const IMAGES_QUERY: &str = "?api-version=preview";

fn config_of(upstream: &UpstreamSnapshot) -> Result<Arc<AzureUpstreamConfig>, ValidationError> {
    upstream.config(KIND, parse_azure_upstream_config)
}

/// `openAIHeaders`.
fn openai_headers(config: &AzureUpstreamConfig, is_json: bool) -> HttpHeaders {
    let mut headers = HttpHeaders::new();
    headers.set_secret("api-key", &config.api_key);
    if is_json {
        headers.append("content-type", "application/json");
    }
    headers
}

fn request(config: &AzureUpstreamConfig, url: String, body: HttpRequestBody) -> OutboundHttpRequest {
    OutboundHttpRequest {
        url,
        method: "POST",
        headers: openai_headers(config, matches!(body, HttpRequestBody::Json(_))),
        body,
    }
}

fn openai(upstream: &UpstreamSnapshot, path: &str, body: HttpRequestBody) -> Result<OutboundHttpRequest> {
    let config = config_of(upstream)?;
    Ok(request(&config, openai_v1_url(&config.endpoint, path)?, body))
}

fn openai_as_is<Op: ProtocolOp<Request = Json>>(call: &UpstreamCall<Op>, path: &str) -> Result<OutboundHttpRequest> {
    let body = with_model(&call.request, &call.model.upstream_model_id)?;
    openai(&call.upstream, path, body)
}

fn anthropic(
    upstream: &UpstreamSnapshot,
    path: &str,
    beta: &[String],
    body: HttpRequestBody,
) -> Result<OutboundHttpRequest> {
    let config = config_of(upstream)?;
    let mut headers = HttpHeaders::new();
    headers.set_secret("x-api-key", &config.api_key);
    headers.append("anthropic-version", ANTHROPIC_VERSION);
    headers.append("content-type", "application/json");
    set_anthropic_beta(&mut headers, beta);
    Ok(OutboundHttpRequest {
        url: format!("{}{path}", anthropic_base_url(&config.endpoint)?),
        method: "POST",
        headers,
        body,
    })
}

const RESPONSES: ResponsesRoute = ResponsesRoute {
    home: |call| {
        let is_kept = call.model.options.openai_responses_store != ResponsesStore::ForceFalse;
        Ok(ResponsesHome {
            retention_seconds: if is_kept { RESPONSES_RETENTION_SECONDS } else { 0 },
            scope_key: openai_v1_url(&config_of(&call.upstream)?.endpoint, "/responses")?,
            allows_web_socket: true,
        })
    },
    http: |call, responses| {
        let path = match responses.action {
            ResponsesAction::Generate => "/responses",
            ResponsesAction::Compact => "/responses/compact",
        };
        let body = responses_body(responses, &call.model.upstream_model_id)?;
        openai(&call.upstream, path, body)
    },
    // https://learn.microsoft.com/en-us/azure/foundry/openai/how-to/websockets
    web_socket: |call, payload, connection_key| {
        let config = config_of(&call.upstream)?;
        Ok(ResponsesTurn {
            connection_key,
            url: to_web_socket_url(&openai_v1_url(&config.endpoint, "/responses")?)?,
            headers: openai_headers(&config, false),
            message: responses_message(payload, &call.model.upstream_model_id)?,
            max_message_bytes: None,
            control_events: None,
            // Azure drops `response.interrupt` without a word.
            can_interrupt: false,
        })
    },
};

/// `azurePipelines`.
pub fn azure_pipelines() -> UpstreamPipelines {
    UpstreamPipelines {
        openai_completions: over_http::<ops::OpenAICompletions>(|call, _| openai_as_is(call, "/completions")),
        openai_chat_completions: over_http::<ops::OpenAIChatCompletions>(|call, payload| {
            let body = streamed_with_model(payload, &call.model.upstream_model_id)?;
            openai(&call.upstream, "/chat/completions", body)
        }),
        openai_responses: Some(Arc::new(|mut call: UpstreamCall<ops::OpenAIResponses>| {
            Box::pin(async move {
                // Azure still wants namespaces described.
                // https://github.com/openai/codex/issues/37380
                if let Some(payload) = call.request.payload.as_object_mut() {
                    fill_empty_namespace_descriptions(payload);
                }
                RESPONSES.serve(&call).await
            })
        })),
        anthropic_messages: over_http::<ops::AnthropicMessages>(|call, messages| {
            let body = streamed_with_model(&messages.payload, &call.model.upstream_model_id)?;
            anthropic(&call.upstream, "/v1/messages", &messages.anthropic_beta, body)
        }),
        anthropic_messages_count_tokens: over_http::<ops::AnthropicMessagesCountTokens>(|call, messages| {
            let body = with_model(&messages.payload, &call.model.upstream_model_id)?;
            let path = "/v1/messages/count_tokens";
            anthropic(&call.upstream, path, &messages.anthropic_beta, body)
        }),
        openai_embeddings: over_http::<ops::OpenAIEmbeddings>(|call, _| openai_as_is(call, "/embeddings")),
        openai_images_generations: over_http::<ops::OpenAIImagesGenerations>(|call, _| {
            openai_as_is(call, &format!("/images/generations{IMAGES_QUERY}"))
        }),
        openai_images_edits: over_http::<ops::OpenAIImagesEdits>(|call, edits| {
            let body = edits.serialize(&call.model.upstream_model_id);
            openai(&call.upstream, &format!("/images/edits{IMAGES_QUERY}"), body)
        }),
        openai_audio_transcriptions: over_http::<ops::OpenAIAudioTranscriptions>(|call, transcription| {
            let config = config_of(&call.upstream)?;
            let url = transcription_url(&config.endpoint, &call.model.upstream_model_id)?;
            Ok(request(&config, url, transcription.serialize(None)))
        }),
        decision: over_http::<ops::Decision>(|call, decision| {
            let config = config_of(&call.upstream)?;
            let target = call.model.require_decision_target()?;
            let path = target.path.as_deref().unwrap_or(target.protocol.default_path());
            let url = format!("{}{path}", resource_root_url(&config.endpoint)?);
            let body = decision.serialize(target.protocol, &call.model.upstream_model_id)?;
            Ok(request(&config, url, HttpRequestBody::Json(body.into())))
        }),
        ..UpstreamPipelines::default()
    }
}
