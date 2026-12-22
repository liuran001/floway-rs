//! Port of `upstreams/vertex/runtime/src/pipelines`.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject, ObjectExt as _};
use floway_protocols::common::HttpRequestBody;
use floway_upstream_runtime::compose::{BuildRequest, send_built, streamed_with_model};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::ops::{self, Handler, OperationOk, ProtocolOp, UpstreamCall, UpstreamPipelines};
use floway_upstream_runtime::send::Exchange;
use floway_upstream_runtime::{OperationError, OutboundHttpRequest};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::UpstreamSnapshot;

use crate::KIND;
use crate::access_token::AccessTokens;
use crate::config::{VertexUpstreamConfig, parse_vertex_upstream_config};
use crate::credentials::TokenExchangeError;
use crate::endpoints::{
    anthropic_count_tokens_url, anthropic_messages_url, decisions_url, gemini_url, openai_chat_completions_url,
};
use crate::model_id::{VertexModelId, anthropic_model};

/// The version of Messages, which Vertex wants in the body rather than in a
/// header.
/// <https://platform.claude.com/docs/en/build-with-claude/claude-models-on-google-cloud/google-managed#making-requests>
const ANTHROPIC_VERSION: &str = "vertex-2023-10-16";

fn config_of(upstream: &UpstreamSnapshot) -> Result<Arc<VertexUpstreamConfig>, ValidationError> {
    upstream.config(KIND, parse_vertex_upstream_config)
}

fn request(url: String, body: HttpRequestBody) -> OutboundHttpRequest {
    let mut headers = HttpHeaders::new();
    headers.append("content-type", "application/json");
    OutboundHttpRequest {
        url,
        method: "POST",
        headers,
        body,
    }
}

fn anthropic(url: String, body: JsonObject, beta: &[String]) -> OutboundHttpRequest {
    let mut outbound = request(url, HttpRequestBody::Json(body.into()));
    set_anthropic_beta(&mut outbound.headers, beta);
    outbound
}

fn object(payload: &Json) -> Result<&JsonObject> {
    payload.as_object().context("Expected a JSON object")
}

fn token_failure(error: anyhow::Error) -> OperationError {
    match floway_upstream_runtime::oauth::find_error::<TokenExchangeError>(&error) {
        Some(TokenExchangeError { head, body }) => OperationError::Raw {
            head: head.clone(),
            body: body.clone(),
        },
        None => OperationError::from_token_failure(error),
    }
}

fn is_unauthorized<T>(answer: &Exchange<T>) -> bool {
    matches!(&answer.outcome, Err(error) if error.is_unauthorized())
}

/// `vertexAuthenticateRequestStage`: sends the request with an access token,
/// and once more with a new one if an older one was refused.
async fn serve<Op: ProtocolOp>(
    tokens: &Arc<AccessTokens>,
    call: &UpstreamCall<Op>,
    build: BuildRequest<Op>,
) -> Exchange<OperationOk<Op::Response>> {
    let prepared = build(call, &call.request).and_then(|built| Ok((built, config_of(&call.upstream)?)));
    let (built, config) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let repo = &*call.services.repo;
    let mut is_retry = false;
    loop {
        let lease = tokens.acquire(&call.upstream, &config, &call.services, is_retry).await;
        let lease = match lease {
            Ok(lease) => lease,
            Err(error) => return Exchange::undialed(token_failure(error)),
        };
        let token = lease.entry.token;
        let mut outbound = built.clone();
        config
            .credentials
            .set_headers(&mut outbound.headers, &config.project_id);
        outbound.headers.set_secret("authorization", format!("Bearer {token}"));
        let answer = send_built(call, &call.request, Ok(outbound)).await;
        if !is_unauthorized(&answer) {
            return answer;
        }
        if let Err(error) = tokens.invalidate(&call.upstream.id, &token, repo).await {
            return Exchange::undialed(OperationError::Internal(error));
        }
        if lease.freshly_minted || is_retry {
            return answer;
        }
        is_retry = true;
    }
}

/// `vertexPipelines`.
pub fn vertex_pipelines() -> UpstreamPipelines {
    let tokens = Arc::new(AccessTokens::default());
    fn authenticated<Op: ProtocolOp>(tokens: &Arc<AccessTokens>, build: BuildRequest<Op>) -> Option<Handler<Op>> {
        let tokens = tokens.clone();
        Some(Arc::new(move |call: UpstreamCall<Op>| {
            let tokens = tokens.clone();
            Box::pin(async move { serve(&tokens, &call, build).await })
        }))
    }
    UpstreamPipelines {
        openai_chat_completions: authenticated::<ops::OpenAIChatCompletions>(&tokens, |call, payload| {
            let id = &call.model.upstream_model_id;
            // A bare id is one of Google's own models.
            // https://docs.cloud.google.com/vertex-ai/generative-ai/docs/migrate/openai/auth-and-credentials
            let model = match VertexModelId::split(id).publisher {
                Some(_) => id.clone(),
                None => format!("google/{id}"),
            };
            let url = openai_chat_completions_url(&*config_of(&call.upstream)?);
            Ok(request(url, streamed_with_model(payload, &model)?))
        }),
        anthropic_messages: authenticated::<ops::AnthropicMessages>(&tokens, |call, messages| {
            let config = config_of(&call.upstream)?;
            let model = anthropic_model(&call.model.upstream_model_id)?;
            let mut body = object(&messages.payload)?.clone();
            body.shift_remove("model");
            body.set("anthropic_version", ANTHROPIC_VERSION);
            body.set("stream", true);
            Ok(anthropic(
                anthropic_messages_url(&config, model),
                body,
                &messages.anthropic_beta,
            ))
        }),
        anthropic_messages_count_tokens: authenticated::<ops::AnthropicMessagesCountTokens>(
            &tokens,
            |call, messages| {
                let config = config_of(&call.upstream)?;
                let mut body = object(&messages.payload)?.clone();
                body.set("anthropic_version", ANTHROPIC_VERSION);
                body.set("model", anthropic_model(&call.model.upstream_model_id)?);
                Ok(anthropic(
                    anthropic_count_tokens_url(&config),
                    body,
                    &messages.anthropic_beta,
                ))
            },
        ),
        gemini_generate_content: authenticated::<ops::GeminiGenerateContent>(&tokens, |call, payload| {
            let config = config_of(&call.upstream)?;
            let url = gemini_url(&config, &call.model.upstream_model_id, "streamGenerateContent?alt=sse");
            Ok(request(url, HttpRequestBody::Json(payload.clone())))
        }),
        // Unlike the Gemini API, which takes a whole request in an envelope,
        // Vertex takes what it counts and refuses the rest.
        // https://docs.cloud.google.com/vertex-ai/docs/reference/rest/v1/projects.locations.publishers.models/countTokens
        gemini_generate_content_count_tokens: authenticated::<ops::GeminiGenerateContentCountTokens>(
            &tokens,
            |call, payload| {
                let config = config_of(&call.upstream)?;
                let mut counted = JsonObject::new();
                for field in ["contents", "systemInstruction", "tools", "generationConfig"] {
                    if let Some(value) = payload.get(field) {
                        counted.set(field, value.clone());
                    }
                }
                let url = gemini_url(&config, &call.model.upstream_model_id, "countTokens");
                Ok(request(url, HttpRequestBody::Json(counted.into())))
            },
        ),
        decision: authenticated::<ops::Decision>(&tokens, |call, decision| {
            let config = config_of(&call.upstream)?;
            let target = call.model.require_decision_target()?;
            let body = decision.serialize(target.protocol, &call.model.upstream_model_id)?;
            Ok(request(decisions_url(&config), HttpRequestBody::Json(body.into())))
        }),
        ..UpstreamPipelines::default()
    }
}
