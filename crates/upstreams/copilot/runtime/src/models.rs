//! The models of a seat. Port of `models.ts`, `fetch-models.ts` and
//! `defaults.ts` in `upstreams/copilot/runtime/src`.

use std::sync::Arc;

use anyhow::{Context as _, Error, Result, bail};
use floway_http::{FetchRequest, HttpHeaders};
use floway_protocols::common::BufferedHttpBody;
use floway_protocols::decision::DecisionProtocol;
use floway_upstream_runtime::models_fetch::{UpstreamModelsUnavailableError, fetch_upstream_models};
use floway_upstream_runtime::oauth::find_error;
use floway_upstream_runtime::registry::UpstreamAccess;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{
    DecisionTarget, GenerationModelInfo, Modalities, Modality, OpaqueBlobCompatibilityScope, UpstreamModel,
};
use floway_upstream_shared::options::{
    ResponsesCompaction, ResponsesStore, Support, UpstreamOptionOverrides, UpstreamOptionValues,
};
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Map, Value, json};

use crate::config::copilot_config;
use crate::generation::{generation, limits};
use crate::headers::copilot_headers;
use crate::pricing::pricing_for_public_model;
use crate::raw_model::{Lanes, RawModel, base, known_models, merge_known};
use crate::state::CopilotState;
use crate::token::{CopilotTokens, Seat, TokenRefusedError};

/// `COPILOT_DEFAULT_OPTIONS`.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        // `/chat/completions` takes no tools of the type `custom`, `/responses`
        // does.
        openai_chat_completions_custom_tools: Support::Shim,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_web_search: Support::Shim,
        openai_responses_image_generation: Support::Shim,
        // Copilot keeps the encrypted schema of collaboration for itself.
        // https://github.com/Menci/Floway/pull/273
        openai_responses_collaboration: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        // `/responses` refuses `store: true`: "store is not supported".
        openai_responses_store: ResponsesStore::ForceFalse,
        anthropic_messages_web_search: Support::Shim,
        anthropic_messages_strip_billing_attribution: true,
        gemini_generate_content_web_search: Support::Shim,
        gemini_generate_content_url_context: Support::Shim,
        ..UpstreamOptionValues::default()
    }
}

/// `supportsInlineSystem`: whether a model of Claude's takes a message with the
/// role `system` in the middle of a conversation, which it is by its version:
/// from 4.8 on. Of the models that Copilot had when this was tried, Opus 4.8,
/// Opus 5 and Sonnet 5 took one as the last message, and Opus 4.6 and 4.7,
/// Sonnet 4.6 and Haiku 4.5 did not. The servers of older models are Bedrock,
/// Vertex and Anthropic by turns, and refuse it in words of their own, so none
/// of them says more than another. The beta `mid-conversation-system-2026-04-07`
/// changes nothing where it is taken, and Vertex refuses it.
fn takes_inline_system(id: &str) -> bool {
    let family_and_version = || {
        let name = id.strip_prefix("claude-")?;
        let family = name.find(|char: char| !char.is_ascii_lowercase())?;
        let version = name[family..].strip_prefix('-').filter(|_| family > 0)?;
        let (major, minor) = version.split_once(['.', '-']).unwrap_or((version, "0"));
        let number = |text: &str| {
            let is_number = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            is_number.then(|| text.parse::<f64>().unwrap_or(f64::INFINITY))
        };
        Some((number(major)?, number(minor)?))
    };
    family_and_version().is_some_and(|(major, minor)| major > 4.0 || major == 4.0 && minor >= 8.0)
}

/// `defaultOptionsForCopilotModel`: what an operator cannot change, as the
/// model would refuse the request.
fn pinned_options(id: &str) -> Option<UpstreamOptionOverrides> {
    let inline_system = match id.starts_with("claude-") {
        true if takes_inline_system(id) => "rewrite-disallowed",
        true => "rewrite-all",
        false => return None,
    };
    let pinned = [("inlineSystem".to_owned(), inline_system.into())];
    Some(UpstreamOptionOverrides(Map::from_iter(pinned)))
}

/// `copilotDecisionTarget`. The path tells the protocol, and a model answers no
/// other: "no_available_model_endpoints".
fn decision_target(family: &[RawModel<'_>]) -> Result<DecisionTarget> {
    let paths: Vec<_> = family.iter().filter_map(|model| model.paths()).flatten().collect();
    let mut protocols: Vec<DecisionProtocol> = Vec::new();
    for path in &paths {
        let protocol = match path.strip_prefix("/v1").unwrap_or(path) {
            "/systemone" => DecisionProtocol::TypesafeSystemone,
            "/decisions" => DecisionProtocol::OpenAIDecisions,
            _ => continue,
        };
        if !protocols.contains(&protocol) {
            protocols.push(protocol);
        }
    }
    let problem = match *protocols {
        [protocol] => return Ok(DecisionTarget { protocol, path: None }),
        [] => "no decision path".to_owned(),
        _ => {
            let names: Vec<_> = protocols.iter().map(|protocol| protocol.as_str()).collect();
            format!("multiple decision dialects ({})", names.join(", "))
        }
    };
    bail!(
        "Copilot decision model advertises {problem} in supported_endpoints {}",
        json!(paths)
    );
}

/// `copilotModelEndpoints`: of the endpoints for text the one that keeps most
/// of what a model says. Those for images are two that are asked for apart.
fn endpoints(family: &[RawModel<'_>]) -> ModelEndpoints {
    use ModelEndpoint::*;
    let is_served = |endpoint: &ModelEndpoint| family.iter().any(|model| model.serves(*endpoint));
    let text = [
        OpenaiResponses,
        AnthropicMessages,
        OpenaiChatCompletions,
        OpenaiEmbeddings,
    ];
    if let Some(endpoint) = text.into_iter().find(is_served) {
        return ModelEndpoints::of(&[endpoint]);
    }
    let images = [OpenaiImagesGenerations, OpenaiImagesEdits];
    let images: ModelEndpoints = images.into_iter().filter(is_served).collect();
    if images.is_empty() && is_served(&Decision) {
        return ModelEndpoints::of(&[Decision]);
    }
    images
}

/// Whether what a client may refer to later is what every model of OpenAI's
/// understands.
fn is_openai(id: &str, owner: Option<&str>) -> bool {
    let is_reasoning_model = |name: &str| {
        let rest = name.strip_prefix(['1', '3', '4']);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    };
    owner.is_some_and(|owner| owner.to_lowercase() == "openai")
        || id.starts_with("gpt-")
        || id.starts_with("codex-")
        || id.strip_prefix('o').is_some_and(is_reasoning_model)
}

/// `finalizeCopilotModels`: the models as clients see them, each with its
/// lanes.
fn public_models(raw_models: &[RawModel<'_>], overrides: &UpstreamOptionOverrides) -> Result<Vec<UpstreamModel>> {
    let lanes = Lanes::of(raw_models);
    let model = |(id, family): (&String, &Vec<RawModel<'_>>)| {
        let base = base(id, family).context("A family has a model")?;
        let endpoints = endpoints(family);
        let kind = endpoints.kind();
        let mut generation = generation(id, base, family).filter(|_| kind == ModelKind::Generation);
        if endpoints.has_image() && !endpoints.has_text_generation() {
            let modalities = Some(Modalities {
                input: vec![Modality::Text, Modality::Image],
                output: vec![Modality::Image],
            });
            generation = Some(GenerationModelInfo {
                modalities,
                ..generation.unwrap_or_default()
            });
        }
        let owned_by = base.text("owned_by");
        let is_decision = endpoints.has(ModelEndpoint::Decision);
        let option_overrides = pinned_options(id);
        let layers = [Some(overrides), option_overrides.as_ref()];
        let raw: Vec<_> = family.iter().map(|model| model.0).collect();
        Ok(UpstreamModel {
            display_name: Some(base.text("display_name").or(base.text("name")).unwrap_or(id).to_owned()),
            owned_by: owned_by.map(str::to_owned),
            created: base.0.get("created").and_then(floway_json::read_finite),
            limits: limits(family),
            kind,
            pricing: pricing_for_public_model(id),
            generation,
            endpoints,
            opaque_blob_compatibility_scope: OpaqueBlobCompatibilityScope {
                bind_to_upstream: true,
                key: is_openai(id, owned_by).then(|| "openai".to_owned()),
            },
            upstream_data: Some(json!({ "rawModels": raw })),
            decision_target: is_decision.then(|| decision_target(family)).transpose()?,
            options: default_options().resolve(layers)?,
            option_overrides,
            ..UpstreamModel::listed(id)
        })
    };
    lanes.families.iter().map(model).collect()
}

/// A token that GitHub refused is told as if the list itself had been.
fn unavailable(error: Error) -> Error {
    let Some(refused) = find_error::<TokenRefusedError>(&error) else {
        return UpstreamModelsUnavailableError::failed(error).into();
    };
    let mut headers: HttpHeaders = refused.head.headers.clone();
    let body = match &refused.body {
        BufferedHttpBody::None => String::new(),
        BufferedHttpBody::Json(body) => {
            if !headers.has("content-type") {
                headers.set("content-type", "application/json");
            }
            body.stringify().unwrap_or_default()
        }
        // What `new Response(text)` states.
        BufferedHttpBody::Text(text) => {
            if !headers.has("content-type") {
                headers.set("content-type", "text/plain;charset=UTF-8");
            }
            text.to_string()
        }
        BufferedHttpBody::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
    };
    UpstreamModelsUnavailableError::answered(refused.head.status, headers, body).into()
}

/// `isCopilotModelsResponse`: the listed models, if it is a list.
fn listed(response: Value) -> Option<Vec<Value>> {
    let Value::Object(mut response) = response else {
        return None;
    };
    let is_model = |model: &Value| model.get("id").is_some_and(Value::is_string);
    let data = response.remove("data");
    match (response.get("object"), data) {
        (Some(Value::String(_)), Some(Value::Array(models))) if models.iter().all(is_model) => Some(models),
        _ => None,
    }
}

/// `getCopilotModels`.
pub async fn fetch_models(
    tokens: &Arc<CopilotTokens>,
    record: &UpstreamRecord,
    access: UpstreamAccess,
) -> Result<Vec<UpstreamModel>> {
    let config = copilot_config(record)?;
    let id = &record.id;
    let UpstreamAccess { fetcher, repo } = access;
    let stored = repo.get_by_id(id).await?;
    let (stored, version) = stored.with_context(|| format!("Copilot upstream {id} disappeared mid-request"))?;
    let known = CopilotState::read(&stored.state)?.known_models();
    let seat = Seat {
        upstream_id: id.clone(),
        version,
        github_host: config.github_host,
        github_token: config.github_token,
        repo: repo.clone(),
        fetcher: fetcher.clone(),
    };
    let token = tokens.acquire(seat).await.map_err(unavailable)?.token;
    // https://github.com/caozhiyuan/copilot-api/blob/dc3d4aaf249d534bc66d5f1cb221ac29489b9753/src/lib/api-config.ts
    let request = FetchRequest {
        url: format!("{}/models", token.base_url),
        method: "GET".to_owned(),
        headers: copilot_headers(&token.token, "model-access").to_request(),
        body: None,
    };
    let models = Arc::new(fetch_upstream_models(fetcher.fetch(request), listed).await?);
    let now = repo.now_ms();
    let known = merge_known(known, &models, now);
    // The exchange of the token, for one, has written the state since it was
    // read. If it cannot be kept, the list still serves the caller.
    let keep = move |current: Value, _| {
        let state = CopilotState::read(&current)?;
        let known = merge_known(state.known_models(), &models, now);
        Ok(state.with("knownModels", known))
    };
    if let Err(error) = repo.save_state(id, Box::new(keep)).await {
        tracing::warn!("Failed to persist Copilot known-models for {id}: {error:#}");
    }
    public_models(&known_models(&known, now), &record.option_overrides)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_which_models_take_inline_instructions() {
        for id in [
            "claude-opus-4-8",
            "claude-opus-4.10",
            "claude-sonnet-5",
            "claude-newer-12-1",
        ] {
            assert!(takes_inline_system(id), "{id}");
        }
        for id in [
            "claude-opus-4-7",
            "claude-opus-4",
            "claude-3-5-sonnet",
            "claude-opus-5-fast",
            "claude--5",
            "gpt-5",
        ] {
            assert!(!takes_inline_system(id), "{id}");
        }
    }

    #[test]
    fn tells_models_of_openai() {
        for id in ["gpt-5", "o1", "o3-mini", "codex-x"] {
            assert!(is_openai(id, None), "{id}");
        }
        assert!(is_openai("own", Some("OpenAI")));
        for id in ["o2", "o1x", "gemini-3", "codex"] {
            assert!(!is_openai(id, None), "{id}");
        }
    }
}
