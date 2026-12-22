//! The catalog of the coding service. Port of
//! `upstreams/kimi-code/runtime/src/models.ts`.
//!
//! Capabilities and efforts are as the catalog states them. The names it shows
//! make public ids and tell versions apart; only its own ids are sent to Kimi.
//! <https://www.kimi.com/code/docs/en/kimi-code/models.html>
//! <https://github.com/MoonshotAI/kimi-cli/blob/9ab1286b8fe4e6bcd116949a27ce5e0ac3389c82/src/kimi_cli/auth/platforms.py#L27-L50>

use std::collections::HashSet;

use anyhow::{Result, bail};
use floway_http::Fetcher;
use floway_upstream_runtime::models_fetch::{UpstreamModelsUnavailableError, fetch_upstream_models};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints};
use floway_upstream_shared::model::{
    GenerationModelInfo, Modalities, Modality, Reasoning, ReasoningEffort, UpstreamModel,
};
use floway_upstream_shared::options::UpstreamOptionValues;
use serde_json::{Map, Value};

use crate::config::KimiCodeUpstreamConfig;
use crate::model_name::{ModelName, label, public_model_id};
use crate::pricing::pricing_for_public_model;
use crate::validation::{number, object, refuse, string};

const ENDPOINTS: ModelEndpoints = ModelEndpoints::of(&[
    ModelEndpoint::OpenaiChatCompletions,
    ModelEndpoint::OpenaiResponses,
    ModelEndpoint::AnthropicMessages,
]);

/// `KimiCodeUpstreamData`: the ids of a model for either speed.
pub fn upstream_data(standard: Option<&str>, fast: Option<&str>) -> Value {
    let ids = [("standardModelId", standard), ("fastModelId", fast)];
    ids.into_iter()
        .filter_map(|(key, id)| Some((key.to_owned(), Value::from(id?))))
        .collect::<Map<_, _>>()
        .into()
}

struct ListedModel {
    is_fast: bool,
    display_name: String,
    context_length: f64,
    input: Vec<Modality>,
    model: UpstreamModel,
}

fn reasoning(listed: &Map<String, Value>) -> Result<Option<Reasoning>> {
    let is_reasoning = listed.get("supports_reasoning") == Some(&Value::Bool(true));
    let Some(efforts) = listed.get("think_efforts").filter(|_| is_reasoning) else {
        return Ok(None);
    };
    let efforts = object(Some(efforts), "Kimi Code think_efforts")?;
    if efforts.get("support") != Some(&Value::Bool(true)) {
        return Ok(None);
    }
    let Some(valid) = efforts.get("valid_efforts").and_then(Value::as_array) else {
        bail!("Kimi Code valid_efforts must be an array");
    };
    let valid = valid.iter().map(|effort| string(Some(effort), "Kimi Code effort"));
    let mut supported = valid.collect::<Result<Vec<_>, _>>()?;
    let default = string(efforts.get("default_effort"), "Kimi Code default_effort")?;
    if !supported.contains(&default) {
        bail!("Kimi Code default_effort must belong to valid_efforts");
    }
    let has_none = supported.contains(&"none");
    supported.retain(|effort| *effort != "none");
    let Some(first) = supported.first() else {
        return Ok(None);
    };
    let can_disable = has_none || listed.get("supports_thinking_type").and_then(Value::as_str) != Some("only");
    Ok(Some(Reasoning {
        effort: Some(ReasoningEffort {
            default: if default == "none" { first } else { default }.to_owned(),
            supported: supported.into_iter().map(str::to_owned).collect(),
        }),
        can_disable: can_disable.then_some(true),
        ..Reasoning::default()
    }))
}

/// `None` for a model that is not offered.
fn listed_model(listed: &Value, options: &UpstreamOptionValues) -> Result<Option<ListedModel>> {
    let listed = object(Some(listed), "Kimi Code model")?;
    let upstream_model_id = string(listed.get("id"), "Kimi Code model.id")?;
    let display_name = string(listed.get("display_name"), "Kimi Code model.display_name")?;
    let Some(id) = public_model_id(upstream_model_id, display_name) else {
        tracing::warn!(
            "Skipping Kimi Code model with an unrecognized display name: {upstream_model_id} {display_name}"
        );
        return Ok(None);
    };
    // Variants with a smaller context are left out as a matter of presentation:
    // the documented one of 256K costs quota differently.
    // https://www.kimi.com/code/docs/en/kimi-code/models.html
    if id.ends_with("-256k") {
        return Ok(None);
    }
    let mut input = vec![Modality::Text];
    if listed.get("supports_image_in") == Some(&Value::Bool(true)) {
        input.push(Modality::Image);
    }
    let reasoning = reasoning(listed)?;
    let created = match listed.get("created") {
        None => None,
        created => Some(number(created, "Kimi Code model.created")?),
    };
    let context_length = number(listed.get("context_length"), "Kimi Code model.context_length")?;
    // K2.7 Code has no lane of standard speed. Its row, under an id that does
    // not say so, only takes requests that choose fast.
    // https://www.kimi.com/code/docs/en/kimi-code/models.html
    let is_fast = upstream_model_id.ends_with("-highspeed");
    let own_id = Some(upstream_model_id);
    let mut model = UpstreamModel {
        id,
        created,
        owned_by: Some("kimi".to_owned()),
        endpoints: ENDPOINTS,
        generation: Some(GenerationModelInfo {
            image_detail_original: None,
            modalities: None,
            reasoning,
        }),
        upstream_data: Some(if is_fast {
            upstream_data(None, own_id)
        } else {
            upstream_data(own_id, None)
        }),
        options: options.clone(),
        ..UpstreamModel::listed(upstream_model_id)
    };
    model.kind = ENDPOINTS.kind();
    Ok(Some(ListedModel {
        is_fast,
        display_name: display_name.to_owned(),
        context_length,
        input,
        model,
    }))
}

/// `projectCatalog`.
fn project_catalog(listing: &Value, options: &UpstreamOptionValues) -> Result<Vec<UpstreamModel>> {
    let listing = object(Some(listing), "Kimi Code models")?;
    let Some(data) = listing.get("data").and_then(Value::as_array) else {
        return Ok(refuse("Kimi Code models.data", "must be an array")?);
    };
    let models = data.iter().map(|listed| listed_model(listed, options));
    let models: Vec<_> = models.filter_map(Result::transpose).collect::<Result<_>>()?;

    // An ending does not make two rows one model: `kimi-for-coding` is K2.8
    // Preview and `kimi-for-coding-highspeed` K2.7 Code. Were they paired, a
    // request for speed would get another generation of the model.
    // https://www.kimi.com/code/docs/en/kimi-code/models.html
    let mut fast_lanes: Vec<(&str, &ListedModel)> = Vec::new();
    for fast in models.iter().filter(|model| model.is_fast) {
        let is_base = |base: &&ListedModel| !base.is_fast && base.model.id == fast.model.id;
        let Some(base) = models.iter().rfind(is_base) else {
            continue;
        };
        let (name, base_name) = (
            ModelName::parse(&fast.display_name),
            ModelName::parse(&base.display_name),
        );
        if name.is_none() || name != base_name {
            continue;
        }
        let base_id = base.model.upstream_model_id.as_str();
        match fast_lanes.iter_mut().find(|(id, _)| *id == base_id) {
            Some((_, lane)) => *lane = fast,
            None => fast_lanes.push((base_id, fast)),
        }
    }
    let is_lane = |id: &str| fast_lanes.iter().any(|(_, fast)| fast.model.upstream_model_id == id);
    let mut families = Vec::new();
    let mut ids = HashSet::new();
    for base in models.iter().filter(|model| !is_lane(&model.model.upstream_model_id)) {
        let mut model = base.model.clone();
        let own_id = model.upstream_model_id.clone();
        let mut input = base.input.clone();
        let mut context_length = base.context_length;
        if let Some((_, fast)) = fast_lanes.iter().find(|(id, _)| *id == own_id) {
            context_length = context_length.min(fast.context_length);
            input.retain(|modality| fast.input.contains(modality));
            model.upstream_data = Some(upstream_data(Some(&own_id), Some(&fast.model.upstream_model_id)));
        }
        model.limits.max_context_window_tokens = Some(context_length);
        if let Some(generation) = &mut model.generation {
            generation.modalities = Some(Modalities {
                input,
                output: vec![Modality::Text],
            });
        }
        if !ids.insert(model.id.clone()) {
            bail!("Kimi Code catalog contains conflicting model families: {}", model.id);
        }
        families.push((model, base.display_name.as_str()));
    }
    if families.is_empty() {
        bail!("Kimi Code catalog contains no publishable models");
    }
    let published = families.into_iter().map(|(mut model, display_name)| {
        model.pricing = pricing_for_public_model(&model.id);
        model.display_name = Some(label(display_name)?);
        Ok(model)
    });
    published.collect()
}

/// `fetchKimiCodeModels`.
pub async fn fetch_models(
    config: &KimiCodeUpstreamConfig,
    fetcher: &dyn Fetcher,
    options: &UpstreamOptionValues,
) -> Result<Vec<UpstreamModel>> {
    let listing = config.get("/models", None, fetcher);
    let models = fetch_upstream_models(listing, |listing| Some(project_catalog(&listing, options))).await?;
    Ok(models.map_err(UpstreamModelsUnavailableError::failed)?)
}
