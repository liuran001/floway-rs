//! The operator's models, and those that Google lists.

use std::collections::HashSet;

use anyhow::{Result, anyhow};
use floway_http::{FetchRequest, Fetcher};
use floway_json::read_finite;
use floway_json::string::encode_uri_component;
use floway_protocols::decision::DecisionProtocol;
use floway_upstream_runtime::models_fetch::{UpstreamModelsUnavailableError, fetch_upstream_models};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{DecisionTarget, GenerationModelInfo, Modalities, Modality, UpstreamModel};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::Value;

use crate::pipelines::{API, model_id};
use crate::{aistudio_config, default_options, known};

fn decision_target(kind: ModelKind) -> Option<DecisionTarget> {
    (kind == ModelKind::Decision).then_some(DecisionTarget {
        protocol: DecisionProtocol::GeminiDecisions,
        path: None,
    })
}

pub fn project_manual_models(
    record: &UpstreamRecord,
    manual_models: &[UpstreamModelConfig],
) -> Result<Vec<UpstreamModel>> {
    aistudio_config(record)?;
    let models = manual_models.iter().map(|manual| {
        let model = manual.project(&default_options(), &record.option_overrides)?;
        Ok(UpstreamModel {
            decision_target: decision_target(model.kind),
            upstream_data: None,
            ..model
        })
    });
    models.collect()
}

/// The operator's models, and the listed ones that none of them stands for.
pub async fn get_models(
    record: &UpstreamRecord,
    manual_models: &[UpstreamModelConfig],
    fetcher: &dyn Fetcher,
) -> Result<Vec<UpstreamModel>> {
    let config = aistudio_config(record)?;
    let mut models = project_manual_models(record, manual_models)?;
    if !config.lists_models {
        return Ok(models);
    }
    let options = default_options().resolve([Some(&record.option_overrides)])?;
    let is_stated = |id: &str| {
        manual_models
            .iter()
            .any(|manual| model_id(&manual.upstream_model_id) == id)
    };
    for listed in fetch_listing(&config.api_key, fetcher).await? {
        if let Some(model) = project(&listed).filter(|model| !is_stated(&model.id)) {
            models.push(UpstreamModel {
                options: options.clone(),
                ..model
            });
        }
    }
    Ok(models)
}

/// The most a page may have, which is many times what there is.
/// <https://ai.google.dev/api/models#method:-models.list>
const PAGE_SIZE: usize = 1000;

const MAX_PAGES: usize = 20;

async fn fetch_listing(api_key: &str, fetcher: &dyn Fetcher) -> Result<Vec<Value>> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    let mut token = String::new();
    for _ in 0..MAX_PAGES {
        let mut url = format!("{API}/models?pageSize={PAGE_SIZE}");
        if !token.is_empty() {
            url += &format!("&pageToken={}", encode_uri_component(&token));
        }
        let request = FetchRequest {
            url,
            method: "GET".to_owned(),
            headers: vec![("x-goog-api-key".to_owned(), api_key.to_owned())],
            body: None,
        };
        let page = fetch_upstream_models(fetcher.fetch(request), |listing| {
            let next = listing.get("nextPageToken").and_then(Value::as_str).unwrap_or_default();
            Some((listing.get("models")?.as_array()?.clone(), next.to_owned()))
        });
        let (listed, next) = page.await?;
        for model in listed {
            if model["name"].as_str().is_some_and(|name| seen.insert(name.to_owned())) {
                models.push(model);
            }
        }
        if next.is_empty() {
            return Ok(models);
        }
        token = next;
    }
    let endless = anyhow!("AI Studio's listing of models has more than {MAX_PAGES} pages");
    Err(UpstreamModelsUnavailableError::failed(endless).into())
}

/// What a listed model is served by, or `None` if by nothing that Floway has,
/// such as the Live API.
fn endpoint(id: &str, listed: &Value) -> Option<ModelEndpoint> {
    let methods = listed["supportedGenerationMethods"].as_array()?;
    let has = |name: &str| methods.iter().any(|method| method == name);
    if has("generateContent") {
        return (!known::is_out_of_reach(id)).then_some(ModelEndpoint::GeminiGenerateContent);
    }
    if has("embedContent") {
        return Some(ModelEndpoint::OpenaiEmbeddings);
    }
    has("createDecision").then_some(ModelEndpoint::Decision)
}

/// Pictures and sound are taken by every Gemini. Film and PDFs, too, but
/// Floway's metadata has no word for these.
/// <https://ai.google.dev/gemini-api/docs/gemini-4>
fn modalities(id: &str) -> Modalities {
    let (input, output): (&[_], &[_]) = if known::draws(id) {
        (&[Modality::Text, Modality::Image], &[Modality::Text, Modality::Image])
    } else if known::transcribes(id) {
        (&[Modality::Text, Modality::Audio], &[Modality::Text])
    } else {
        (&[Modality::Text, Modality::Image, Modality::Audio], &[Modality::Text])
    };
    Modalities {
        input: input.to_vec(),
        output: output.to_vec(),
    }
}

/// A listed model, without its options.
fn project(listed: &Value) -> Option<UpstreamModel> {
    let id = model_id(listed["name"].as_str()?);
    let endpoints = ModelEndpoints::of(&[endpoint(id, listed)?]);
    let kind = endpoints.kind();
    let is_generative = kind == ModelKind::Generation;
    let thinks = listed["thinking"] == true;
    let mut model = UpstreamModel {
        display_name: listed["displayName"].as_str().map(str::to_owned),
        owned_by: Some("google".to_owned()),
        kind,
        endpoints,
        pricing: known::pricing(id),
        generation: is_generative.then(|| GenerationModelInfo {
            modalities: Some(modalities(id)),
            image_detail_original: None,
            reasoning: thinks.then(|| known::reasoning(id)),
        }),
        decision_target: decision_target(kind),
        upstream_data: None,
        ..UpstreamModel::listed(id)
    };
    let limit = |name: &str| read_finite(&listed[name]).filter(|limit| *limit > 0.0);
    let input = limit("inputTokenLimit");
    model.limits.max_context_window_tokens = input;
    model.limits.max_prompt_tokens = input;
    // Others are listed with a limit of 1.
    model.limits.max_output_tokens = limit("outputTokenLimit").filter(|_| is_generative);
    Some(model)
}
