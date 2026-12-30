//! Requests to the Gemini API.

mod embeddings;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use floway_http::HttpHeaders;
use floway_json::string::encode_uri_component;
use floway_json::{Json, ObjectExt as _, json};
use floway_protocols::common::HttpRequestBody;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::{over_http, streamed_with_model};
use floway_upstream_runtime::ops::{self, ProtocolOp, UpstreamCall, UpstreamPipelines};

use crate::{KIND, parse_aistudio_upstream_config};

/// Decisions are in `v1beta` only.
/// <https://ai.google.dev/gemini-api/docs/api-versions>
pub const API: &str = "https://generativelanguage.googleapis.com/v1beta";

/// The id of a model that may be named as in the listing, `models/{id}`.
pub fn model_id(name: &str) -> &str {
    name.strip_prefix("models/").unwrap_or(name)
}

enum Auth {
    /// <https://ai.google.dev/gemini-api/docs/api-key>
    ApiKey,
    /// Of the OpenAI-compatible endpoints.
    /// <https://ai.google.dev/gemini-api/docs/openai>
    Bearer,
}

fn request<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    path: &str,
    auth: Auth,
    body: HttpRequestBody,
) -> Result<OutboundHttpRequest> {
    let config = call.upstream.config(KIND, parse_aistudio_upstream_config)?;
    let mut headers = HttpHeaders::new();
    match auth {
        Auth::ApiKey => headers.set_secret("x-goog-api-key", &config.api_key),
        Auth::Bearer => headers.set_secret("authorization", format!("Bearer {}", config.api_key)),
    }
    headers.append("content-type", "application/json");
    Ok(OutboundHttpRequest {
        url: format!("{API}{path}"),
        method: "POST",
        headers,
        body,
    })
}

/// A request to a method of the model.
fn method<Op: ProtocolOp>(call: &UpstreamCall<Op>, method: &str, body: Json) -> Result<OutboundHttpRequest> {
    let model = encode_uri_component(model_id(&call.model.upstream_model_id));
    let path = format!("/models/{model}:{method}");
    request(call, &path, Auth::ApiKey, HttpRequestBody::Json(body))
}

pub fn aistudio_pipelines() -> UpstreamPipelines {
    UpstreamPipelines {
        // https://ai.google.dev/api/generate-content#method:-models.streamgeneratecontent
        gemini_generate_content: over_http::<ops::GeminiGenerateContent>(|call, payload| {
            method(call, "streamGenerateContent?alt=sse", payload.clone())
        }),
        gemini_generate_content_count_tokens: over_http::<ops::GeminiGenerateContentCountTokens>(|call, payload| {
            // Only a whole `generateContentRequest` counts the instructions,
            // tools and settings too. It has to name the model.
            // https://ai.google.dev/api/tokens#method:-models.counttokens
            let mut counted = payload.as_object().context("Expected a JSON object")?.clone();
            counted.set("model", format!("models/{}", model_id(&call.model.upstream_model_id)));
            method(call, "countTokens", json!({ "generateContentRequest": counted }))
        }),
        // Only for models that the operator states with this endpoint; to the
        // listed ones, Floway translates.
        openai_chat_completions: over_http::<ops::OpenAIChatCompletions>(|call, payload| {
            let body = streamed_with_model(payload, model_id(&call.model.upstream_model_id))?;
            request(call, "/openai/chat/completions", Auth::Bearer, body)
        }),
        openai_embeddings: Some(Arc::new(|call: UpstreamCall<ops::OpenAIEmbeddings>| {
            Box::pin(async move { embeddings::embed(&call).await })
        })),
        // https://ai.google.dev/gemini-api/docs/decisions
        decision: over_http::<ops::Decision>(|call, decision| {
            let target = call.model.require_decision_target()?;
            let body = decision.serialize(target.protocol, model_id(&call.model.upstream_model_id))?;
            request(call, "/decisions", Auth::ApiKey, HttpRequestBody::Json(body.into()))
        }),
        ..UpstreamPipelines::default()
    }
}
