//! Port of `gateway/data-plane/src/models/gemini.ts`.

use std::sync::Arc;

use anyhow::{Error, Result};
use axum::response::Response;
use floway_gateway_catalog::{
    AddressableIdEntry, AliasListing, InternalModel, listed_real_models, load_model_listing, merge_aliases_into_models,
};
use floway_gateway_runtime::ApiKeyCaller;
use floway_http::decode_uri_component;
use floway_json::{Json, json};
use floway_upstream_shared::endpoints::ModelKind;
use http::request::Parts;

use super::answer_json;
use crate::hosts::http::unrecorded;
use crate::pipelines::common::gemini_errors::gemini_rpc_error;
use crate::pipelines::common::response::json_response;
use crate::pipelines::common::services::Environment;

/// `isGeminiListedModel`.
fn is_listed(model: &InternalModel) -> bool {
    model.kind == ModelKind::Generation && (model.endpoints.has_chat() || model.endpoints.has_image())
}

/// `toGeminiModel`.
fn to_gemini_model(model: InternalModel) -> Result<Json> {
    let limits = model.limits;
    let mut methods = vec![Json::from("generateContent"), Json::from("streamGenerateContent")];
    if model.endpoints.has_chat() {
        methods.push(Json::from("countTokens"));
    }
    let pricing = model.pricing.map(serde_json::to_value).transpose()?;
    Ok(json!({
        "name": format!("models/{}", model.id),
        "baseModelId": model.id.as_str(),
        "displayName": model.display_name.as_ref().unwrap_or(&model.id).as_str(),
        "supportedGenerationMethods": methods,
        "inputTokenLimit"?: limits.max_prompt_tokens.or(limits.max_context_window_tokens),
        "outputTokenLimit"?: limits.max_output_tokens,
        "temperature": 1.0,
        "topP": 0.95,
        "topK": 40.0,
        "pricing"?: pricing,
    }))
}

/// `loadGeminiModels`: the generation models that GenerateContent reaches,
/// aliases among them.
async fn load_models(environment: &Environment, caller: ApiKeyCaller) -> Result<Vec<InternalModel>> {
    let load = move |repo: floway_gateway_repo::Ctx<'_>| {
        let (surfaces, mut aliases) = load_model_listing(repo, &caller.user, caller.api_key.upstream_ids.as_deref())?;
        let listed = |entries: &[AddressableIdEntry]| -> Vec<AddressableIdEntry> {
            entries
                .iter()
                .filter(|entry| is_listed(&entry.model))
                .cloned()
                .collect()
        };
        let (gateway, caller) = (listed(&surfaces.gateway), listed(&surfaces.caller));
        aliases.retain(|alias| alias.kind == ModelKind::Generation);
        merge_aliases_into_models(
            listed_real_models(&caller),
            &AliasListing {
                aliases: &aliases,
                gateway: &gateway,
                caller: &caller,
                narrow_targets: true,
            },
        )
    };
    environment.repo.call(load).await
}

fn refused(status: u16, message: &str) -> Result<Response> {
    let (status, body) = gemini_rpc_error(status, message, None);
    unrecorded(json_response(status, body))
}

fn load_error(error: &Error) -> Result<Response> {
    refused(502, &error.to_string())
}

/// `serveGeminiModels`.
pub async fn serve_gemini_models(environment: &Environment, caller: ApiKeyCaller, parts: &Parts) -> Result<Response> {
    let list = async {
        let models = load_models(environment, caller).await?.into_iter().map(to_gemini_model);
        let models: Vec<Json> = models.collect::<Result<_>>()?;
        answer_json(parts, &json!({ "models": models })).await
    };
    list.await.or_else(|error| load_error(&error))
}

/// `serveGeminiModelInfo`.
pub async fn serve_gemini_model_info(
    environment: Arc<Environment>,
    caller: ApiKeyCaller,
    parts: Parts,
) -> Result<Response> {
    let segment = parts
        .uri
        .path()
        .split_once("/models/")
        .map_or("", |(_, segment)| segment);
    let named = decode_uri_component(segment).unwrap_or_else(|| segment.to_owned());
    let id = named.strip_prefix("models/").unwrap_or(&named);
    let find = async {
        let models = load_models(&environment, caller).await?;
        match models.into_iter().find(|model| model.id == id) {
            Some(model) => answer_json(&parts, &to_gemini_model(model)?).await,
            None => refused(404, &format!("Model not found: {id}")),
        }
    };
    find.await.or_else(|error| load_error(&error))
}
