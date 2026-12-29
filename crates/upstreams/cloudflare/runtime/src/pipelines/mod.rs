//! Port of `upstreams/cloudflare/runtime/src/pipelines`.
//!
//! Of this server only:
//!
//! - Messages (`/ai/v1/messages`) and streamed Responses, which models of
//!   other providers have (`openai/…`, `anthropic/…`). They are billed to the
//!   account through AI Gateway.
//!   <https://developers.cloudflare.com/ai-gateway/usage/rest-api/>
//! - Images, reranking and decisions of the hosted models (`@cf/…`), which
//!   `/ai/run/{model}` serves in shapes of its own ([`run`]).
//! - The header that keeps a conversation where its prompt is cached, and the
//!   one that names an AI Gateway.

mod audio;
mod chat_completions;
mod images;
mod responses;
mod run;

use std::sync::Arc;

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_json::string::{encode_uri_component, trim};
use floway_protocols::common::HttpRequestBody;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::{over_http, send_built, streamed_with_model, with_model};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::ops::{self, UpstreamCall, UpstreamPipelines};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::UpstreamSnapshot;
use sha2::{Digest as _, Sha256};

pub use images::takes_images;

use crate::{CloudflareUpstreamConfig, KIND, parse_cloudflare_upstream_config};

/// <https://docs.anthropic.com/en/api/versioning>
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Whether Workers AI itself runs the model.
/// <https://developers.cloudflare.com/ai-gateway/usage/rest-api/#model-naming>
fn is_hosted(model: &str) -> bool {
    model.starts_with('@')
}

/// `cloudflareAiUrl`.
pub fn account_url(config: &CloudflareUpstreamConfig, path: &str) -> String {
    let account = encode_uri_component(&config.account_id);
    format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai{path}")
}

/// A request to `path` of the account's API.
fn request(
    upstream: &UpstreamSnapshot,
    path: &str,
    content_type: &str,
    body: HttpRequestBody,
) -> Result<OutboundHttpRequest, ValidationError> {
    let config: Arc<CloudflareUpstreamConfig> = upstream.config(KIND, parse_cloudflare_upstream_config)?;
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {}", config.api_key));
    if let Some(gateway_id) = &config.gateway_id {
        headers.set("cf-aig-gateway-id", gateway_id);
    }
    if !trim(content_type).is_empty() {
        headers.append("content-type", content_type);
    }
    Ok(OutboundHttpRequest {
        url: account_url(&config, path),
        method: "POST",
        headers,
        body,
    })
}

fn json_request(
    upstream: &UpstreamSnapshot,
    path: &str,
    body: HttpRequestBody,
) -> Result<OutboundHttpRequest, ValidationError> {
    request(upstream, path, "application/json", body)
}

/// Headers by which clients tell their conversations apart.
const SESSION_HEADERS: [&str; 4] = [
    "x-session-affinity",
    "x-claude-code-session-id",
    "session-id",
    "session_id",
];

/// Has the turns of a conversation go to the instance that has its prompt in
/// the cache. Cloudflare learns a hash of what the client calls the
/// conversation; without a name for it, nothing is sent.
/// <https://developers.cloudflare.com/workers-ai/features/prompt-caching/#session-affinity-header>
fn keep_session(
    request: &mut OutboundHttpRequest,
    upstream: &UpstreamSnapshot,
    model: &str,
    inbound: &HttpHeaders,
    payload: &Json,
) {
    if !is_hosted(model) {
        return;
    }
    let stated = payload.get("prompt_cache_key").and_then(Json::as_str);
    let mut sent = SESSION_HEADERS.iter().filter_map(|name| inbound.get(name));
    let Some(session) = stated
        .filter(|key| !key.is_empty())
        .or_else(|| sent.find(|id| !id.is_empty()))
    else {
        return;
    };
    let digest = Sha256::new()
        .chain_update(&upstream.id)
        .chain_update([0])
        .chain_update(session)
        .finalize();
    let id = floway_json::encode_hex(&digest[..16]);
    request.headers.set("x-session-affinity", format!("ses_{id}"));
}

/// `cloudflarePipelines`.
pub fn cloudflare_pipelines() -> UpstreamPipelines {
    UpstreamPipelines {
        openai_chat_completions: Some(Arc::new(|call: UpstreamCall<ops::OpenAIChatCompletions>| {
            Box::pin(async move { chat_completions::serve(&call).await })
        })),
        openai_embeddings: Some(Arc::new(|call: UpstreamCall<ops::OpenAIEmbeddings>| {
            Box::pin(async move {
                let model = &call.model.upstream_model_id;
                if run::embeds_here(model) {
                    return run::embed(&call).await;
                }
                let build = || {
                    let body = with_model(&call.request, model)?;
                    Ok(json_request(&call.upstream, "/v1/embeddings", body)?)
                };
                send_built(&call, &call.request, build()).await
            })
        })),
        openai_responses: Some(Arc::new(|call: UpstreamCall<ops::OpenAIResponses>| {
            Box::pin(async move { responses::serve(&call).await })
        })),
        // Counting tokens is not documented.
        anthropic_messages: over_http::<ops::AnthropicMessages>(|call, messages| {
            let body = streamed_with_model(&messages.payload, &call.model.upstream_model_id)?;
            let mut request = json_request(&call.upstream, "/v1/messages", body)?;
            request.headers.set("anthropic-version", ANTHROPIC_VERSION);
            set_anthropic_beta(&mut request.headers, &messages.anthropic_beta);
            Ok(request)
        }),
        openai_audio_transcriptions: Some(Arc::new(|call: UpstreamCall<ops::OpenAIAudioTranscriptions>| {
            Box::pin(async move { audio::serve(&call).await })
        })),
        openai_images_generations: Some(Arc::new(|call: UpstreamCall<ops::OpenAIImagesGenerations>| {
            Box::pin(async move { images::generate(&call).await })
        })),
        openai_images_edits: Some(Arc::new(|call: UpstreamCall<ops::OpenAIImagesEdits>| {
            Box::pin(async move { images::edit(&call).await })
        })),
        rerank: Some(Arc::new(|call: UpstreamCall<ops::Rerank>| {
            Box::pin(async move { run::rerank(&call).await })
        })),
        decision: Some(Arc::new(|call: UpstreamCall<ops::Decision>| {
            Box::pin(async move { run::decide(&call).await })
        })),
        ..UpstreamPipelines::default()
    }
}
