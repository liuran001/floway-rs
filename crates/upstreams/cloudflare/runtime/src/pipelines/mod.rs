//! Port of `upstreams/cloudflare/runtime/src/pipelines`.

mod audio;
mod chat_completions;
mod responses;

use std::sync::Arc;

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::string::{encode_uri_component, trim};
use floway_protocols::common::HttpRequestBody;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::{over_http, with_model};
use floway_upstream_runtime::ops::{self, UpstreamCall, UpstreamPipelines};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::UpstreamSnapshot;

use crate::{CloudflareUpstreamConfig, KIND, parse_cloudflare_upstream_config};

/// A request to `path` of the account's API, `cloudflareAiUrl`.
fn request(
    upstream: &UpstreamSnapshot,
    path: &str,
    content_type: &str,
    body: HttpRequestBody,
) -> Result<OutboundHttpRequest, ValidationError> {
    let config: Arc<CloudflareUpstreamConfig> = upstream.config(KIND, parse_cloudflare_upstream_config)?;
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {}", config.api_key));
    if !trim(content_type).is_empty() {
        headers.append("content-type", content_type);
    }
    let account = encode_uri_component(&config.account_id);
    Ok(OutboundHttpRequest {
        url: format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai{path}"),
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

/// `cloudflarePipelines`.
pub fn cloudflare_pipelines() -> UpstreamPipelines {
    UpstreamPipelines {
        openai_chat_completions: Some(Arc::new(|call: UpstreamCall<ops::OpenAIChatCompletions>| {
            Box::pin(async move { chat_completions::serve(&call).await })
        })),
        openai_embeddings: over_http::<ops::OpenAIEmbeddings>(|call, payload| {
            let body = with_model(payload, &call.model.upstream_model_id)?;
            Ok(json_request(&call.upstream, "/v1/embeddings", body)?)
        }),
        openai_responses: Some(Arc::new(|call: UpstreamCall<ops::OpenAIResponses>| {
            Box::pin(async move { responses::serve(&call).await })
        })),
        openai_audio_transcriptions: Some(Arc::new(|call: UpstreamCall<ops::OpenAIAudioTranscriptions>| {
            Box::pin(async move { audio::serve(&call).await })
        })),
        ..UpstreamPipelines::default()
    }
}
