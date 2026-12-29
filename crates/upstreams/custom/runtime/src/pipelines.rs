//! Port of `upstreams/custom/runtime/src/pipelines` and the paths of
//! `fetch.ts`.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::json;
use floway_json::string::encode_uri_component;
use floway_json::{Json, ObjectExt as _};
use floway_protocols::common::HttpRequestBody;
use floway_protocols::decision::DecisionProtocol;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::client_profiles::claude_code::{
    ClaudeCodeProfileInput, is_allowed_claude_code_inbound_header, order_top_level_keys, shape_claude_code_request,
    strip_tool_use_signatures,
};
use floway_upstream_runtime::compose::{
    ResponsesHome, ResponsesRoute, over_http, responses_body, responses_message, streamed_with_model, with_model,
};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::ops::{self, ProtocolOp, ResponsesAction, UpstreamCall, UpstreamPipelines};
use floway_upstream_runtime::responses_turn::ResponsesTurn;
use floway_upstream_runtime::web_socket::to_web_socket_url;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::client_profiles::ClientProfile;
use floway_upstream_shared::options::ResponsesStore;
use floway_upstream_shared::record::UpstreamSnapshot;
use floway_upstream_shared::url::join_base_and_path;

use crate::KIND;
use crate::config::{CustomAuthStyle, CustomPath, CustomUpstreamConfig, parse_custom_upstream_config};
use crate::models::gemini_model_id;

/// <https://docs.anthropic.com/en/api/versioning>
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

fn config_of(upstream: &UpstreamSnapshot) -> Result<Arc<CustomUpstreamConfig>, ValidationError> {
    upstream.config(KIND, parse_custom_upstream_config)
}

/// `customFilterInboundHeadersStage` / `customAnthropicMessagesFilterInboundHeadersStage`:
/// what the operator's rules (and, for Anthropic Messages with the Claude Code
/// client profile, the curated Claude Code inbound allowlist) make of the
/// client's headers.
fn ruled_headers(config: &CustomUpstreamConfig, inbound: &HttpHeaders, anthropic_messages: bool) -> HttpHeaders {
    let mut headers = HttpHeaders::new();
    if anthropic_messages && config.client_profile == Some(ClientProfile::ClaudeCode) {
        let rule_keys: HashSet<String> = config
            .ingress_headers_rules
            .iter()
            .map(|rule| rule.key.to_ascii_lowercase())
            .collect();
        for entry in inbound.iter() {
            let lower = entry.name.to_ascii_lowercase();
            if rule_keys.contains(&lower) {
                continue;
            }
            if is_allowed_claude_code_inbound_header(&lower)
                && let Some(value) = entry.plain_value()
            {
                headers.append(&entry.name, value);
            }
        }
    }
    for rule in &config.ingress_headers_rules {
        match &rule.value {
            Some(value) => headers.append(&rule.key, value),
            None => {
                for value in inbound.get_all(&rule.key) {
                    headers.append(&rule.key, value);
                }
            }
        }
    }
    headers
}

/// `applyCustomProtocolHeaders`: credentials and the type of the body come
/// before what the rules say.
fn apply_protocol_headers(
    config: &CustomUpstreamConfig,
    mut headers: HttpHeaders,
    auth: CustomAuthStyle,
    is_json: bool,
) -> HttpHeaders {
    for name in ["authorization", "x-api-key", "x-goog-api-key"] {
        headers.remove(name);
    }
    if !config.api_key.is_empty() {
        match auth {
            CustomAuthStyle::Bearer => headers.set_secret("authorization", format!("Bearer {}", config.api_key)),
            CustomAuthStyle::XGoogApiKey => headers.set_secret("x-goog-api-key", &config.api_key),
            CustomAuthStyle::XApiKey => {
                headers.set_secret("x-api-key", &config.api_key);
                if !headers.has("anthropic-version") {
                    headers.set("anthropic-version", ANTHROPIC_VERSION);
                }
            }
        }
    }
    if is_json {
        headers.set("content-type", "application/json");
    } else {
        headers.remove("content-type");
    }
    headers
}

fn headers(config: &CustomUpstreamConfig, inbound: &HttpHeaders, auth: CustomAuthStyle, is_json: bool) -> HttpHeaders {
    apply_protocol_headers(config, ruled_headers(config, inbound, false), auth, is_json)
}

/// The request with `body` to `path`.
fn request<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    config: &CustomUpstreamConfig,
    auth: CustomAuthStyle,
    path: &str,
    body: HttpRequestBody,
) -> OutboundHttpRequest {
    OutboundHttpRequest {
        url: join_base_and_path(&config.base_url, path),
        method: "POST",
        headers: headers(config, &call.headers, auth, matches!(body, HttpRequestBody::Json(_))),
        body,
    }
}

/// The request of an operation of OpenAI with `body`.
fn openai<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    path: CustomPath,
    body: HttpRequestBody,
) -> Result<OutboundHttpRequest> {
    let config = config_of(&call.upstream)?;
    Ok(request(call, &config, CustomAuthStyle::Bearer, config.path(path), body))
}

/// The same with the payload as it is, but for the model.
fn openai_as_is<Op: ProtocolOp<Request = Json>>(
    call: &UpstreamCall<Op>,
    path: CustomPath,
) -> Result<OutboundHttpRequest> {
    openai(call, path, with_model(&call.request, &call.model.upstream_model_id)?)
}

/// `geminiGenerateContentPath`: the model and the action are in the path, and
/// a query parameter asks for a stream of events.
/// <https://ai.google.dev/api/generate-content#method:-models.streamgeneratecontent>
fn gemini<Op: ProtocolOp>(call: &UpstreamCall<Op>, action: &str, body: Json) -> Result<OutboundHttpRequest> {
    let config = config_of(&call.upstream)?;
    let model = encode_uri_component(gemini_model_id(&call.model.upstream_model_id)?);
    let path = config.path_under(CustomPath::GeminiModels, &format!("/{model}:{action}"));
    let auth = CustomAuthStyle::XGoogApiKey;
    Ok(request(call, &config, auth, &path, HttpRequestBody::Json(body)))
}

fn anthropic<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    path: &str,
    payload: &Json,
    beta: &[String],
    count_tokens: bool,
) -> Result<OutboundHttpRequest> {
    let config = config_of(&call.upstream)?;
    let mut base_headers = ruled_headers(&config, &call.headers, true);
    set_anthropic_beta(&mut base_headers, beta);
    let (shaped_payload, shaped_headers, reorder_top_level) =
        if config.client_profile == Some(ClientProfile::ClaudeCode) {
            let mut shaped = shape_claude_code_request(ClaudeCodeProfileInput {
                upstream_id: &call.upstream.id,
                model: &call.model,
                payload: payload.clone(),
                headers: base_headers,
                anthropic_beta: beta,
                files: Some(&call.services.files),
                count_tokens,
                account_uuid: None,
                device_profile: None,
                session_mask_id: None,
                first_party_oauth: false,
                cloak_tools: false,
            })?;
            strip_tool_use_signatures(&mut shaped.payload);
            (shaped.payload, shaped.headers, !count_tokens && !shaped.shaped)
        } else {
            (payload.clone(), base_headers, false)
        };
    let mut body = if count_tokens {
        with_model(&shaped_payload, &call.model.upstream_model_id)?
    } else {
        streamed_with_model(&shaped_payload, &call.model.upstream_model_id)?
    };
    if reorder_top_level && let HttpRequestBody::Json(payload) = &mut body {
        order_top_level_keys(payload);
    }
    Ok(OutboundHttpRequest {
        url: join_base_and_path(&config.base_url, path),
        method: "POST",
        headers: apply_protocol_headers(&config, shaped_headers, CustomAuthStyle::XApiKey, true),
        body,
    })
}

const RESPONSES: ResponsesRoute = ResponsesRoute {
    home: |call| {
        let config = config_of(&call.upstream)?;
        let is_kept = call.model.options.openai_responses_store != ResponsesStore::ForceFalse;
        let url = join_base_and_path(&config.base_url, config.path(CustomPath::Responses));
        Ok(ResponsesHome {
            retention_seconds: if is_kept {
                config.openai_responses_retention_seconds
            } else {
                0
            },
            scope_key: serde_json::json!([url, config.api_key]).to_string(),
            allows_web_socket: config.openai_responses_web_socket,
        })
    },
    http: |call, responses| {
        let config = config_of(&call.upstream)?;
        let path = match responses.action {
            ResponsesAction::Generate => config.path(CustomPath::Responses).to_owned(),
            ResponsesAction::Compact => config.path_under(CustomPath::Responses, "/compact"),
        };
        let body = responses_body(responses, &call.model.upstream_model_id)?;
        Ok(request(call, &config, CustomAuthStyle::Bearer, &path, body))
    },
    web_socket: |call, payload, connection_key| {
        let config = config_of(&call.upstream)?;
        let url = join_base_and_path(&config.base_url, config.path(CustomPath::Responses));
        Ok(ResponsesTurn {
            connection_key,
            url: to_web_socket_url(&url)?,
            headers: headers(&config, &call.headers, CustomAuthStyle::Bearer, false),
            message: responses_message(payload, &call.model.upstream_model_id)?,
            max_message_bytes: None,
            control_events: None,
            can_interrupt: true,
        })
    },
};

/// `customPipelines`.
pub fn custom_pipelines() -> UpstreamPipelines {
    UpstreamPipelines {
        alpha_search: over_http::<ops::AlphaSearch>(|call, _| openai_as_is(call, CustomPath::AlphaSearch)),
        openai_completions: over_http::<ops::OpenAICompletions>(|call, _| openai_as_is(call, CustomPath::Completions)),
        openai_chat_completions: over_http::<ops::OpenAIChatCompletions>(|call, payload| {
            let body = streamed_with_model(payload, &call.model.upstream_model_id)?;
            openai(call, CustomPath::ChatCompletions, body)
        }),
        openai_responses: RESPONSES.handler(),
        anthropic_messages: over_http::<ops::AnthropicMessages>(|call, messages| {
            let config = config_of(&call.upstream)?;
            anthropic(
                call,
                config.path(CustomPath::Messages),
                &messages.payload,
                &messages.anthropic_beta,
                false,
            )
        }),
        anthropic_messages_count_tokens: over_http::<ops::AnthropicMessagesCountTokens>(|call, messages| {
            let path = config_of(&call.upstream)?.path_under(CustomPath::Messages, "/count_tokens");
            anthropic(call, &path, &messages.payload, &messages.anthropic_beta, true)
        }),
        gemini_generate_content: over_http::<ops::GeminiGenerateContent>(|call, payload| {
            gemini(call, "streamGenerateContent?alt=sse", payload.clone())
        }),
        gemini_generate_content_count_tokens: over_http::<ops::GeminiGenerateContentCountTokens>(|call, payload| {
            // Only a whole `generateContentRequest` counts the instructions,
            // tools and settings too. It has to name the model.
            // https://ai.google.dev/api/tokens#method:-models.counttokens
            let model = gemini_model_id(&call.model.upstream_model_id)?;
            let mut request = payload.as_object().cloned().unwrap_or_default();
            request.set("model", format!("models/{model}"));
            gemini(call, "countTokens", json!({ "generateContentRequest": request }))
        }),
        openai_embeddings: over_http::<ops::OpenAIEmbeddings>(|call, _| openai_as_is(call, CustomPath::Embeddings)),
        openai_images_generations: over_http::<ops::OpenAIImagesGenerations>(|call, _| {
            openai_as_is(call, CustomPath::ImagesGenerations)
        }),
        openai_images_edits: over_http::<ops::OpenAIImagesEdits>(|call, edits| {
            let body = edits.serialize(&call.model.upstream_model_id);
            openai(call, CustomPath::ImagesEdits, body)
        }),
        openai_audio_transcriptions: over_http::<ops::OpenAIAudioTranscriptions>(|call, transcription| {
            let body = transcription.serialize(Some(&call.model.upstream_model_id));
            openai(call, CustomPath::AudioTranscriptions, body)
        }),
        rerank: over_http::<ops::Rerank>(|call, rerank| {
            let config = config_of(&call.upstream)?;
            let target = call.model.require_rerank_target()?;
            let path = target.path.as_deref().unwrap_or(target.protocol.default_path());
            let body = rerank.serialize(target.protocol, &call.model.upstream_model_id)?;
            let auth = CustomAuthStyle::Bearer;
            Ok(request(call, &config, auth, path, HttpRequestBody::Json(body.into())))
        }),
        decision: over_http::<ops::Decision>(|call, decision| {
            let config = config_of(&call.upstream)?;
            let target = call.model.require_decision_target()?;
            let path = target.path.as_deref().unwrap_or(target.protocol.default_path());
            let body = decision.serialize(target.protocol, &call.model.upstream_model_id)?;
            // https://aistudio.google.com/docs/decisions-api#quickstart
            let auth = match target.protocol {
                DecisionProtocol::GeminiDecisions => CustomAuthStyle::XGoogApiKey,
                _ => CustomAuthStyle::Bearer,
            };
            Ok(request(call, &config, auth, path, HttpRequestBody::Json(body.into())))
        }),
    }
}
