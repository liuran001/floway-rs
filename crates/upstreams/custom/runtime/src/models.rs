//! Port of `fetch-models.ts` and `models.ts` in `upstreams/custom/runtime/src`.
//!
//! The listing may be OpenAI's (`data` with `created`), Anthropic's (`data`
//! with `created_at`), one of Floway or a superset of these, or Gemini's
//! (`models` with `name`, in pages). A model needs an id; whatever else it
//! states is taken where it is well formed and ignored otherwise.

use anyhow::Result;
use floway_http::{FetchRequest, Fetcher};
use floway_json::string::{encode_uri_component, trim};
use floway_json::{date, read_finite};
use floway_upstream_runtime::models_fetch::fetch_upstream_models;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind, parse_model_kind};
use floway_upstream_shared::model::{
    GenerationModelInfo, Modalities, Modality, ModelLimits, OpaqueBlobCompatibilityScope, UpstreamModel,
    reconcile_generation, validate_output_modalities,
};
use floway_upstream_shared::model_config::{
    UpstreamModelConfig, generation_field, opaque_blob_compatibility_scope_field, pricing_field,
};
use floway_upstream_shared::options::UpstreamOptionValues;
use floway_upstream_shared::record::UpstreamRecord;
use floway_upstream_shared::url::join_base_and_path;
use serde_json::{Map, Value};

use crate::config::{CustomAuthStyle, CustomUpstreamConfig, custom_config};
use crate::default_options;
use crate::infer_endpoints::infer_endpoints;
use crate::pipelines::ANTHROPIC_VERSION;

/// `CustomRawModel`: a model with what its listing says of it. The endpoints,
/// and with them the kind, are not known yet.
struct ListedModel {
    model: UpstreamModel,
    kind: Option<ModelKind>,
}

fn unbound(id: &str) -> UpstreamModel {
    UpstreamModel {
        id: id.to_owned(),
        display_name: None,
        owned_by: None,
        created: None,
        limits: ModelLimits::default(),
        kind: ModelKind::Generation,
        pricing: None,
        generation: None,
        endpoints: ModelEndpoints::NONE,
        upstream_model_id: id.to_owned(),
        opaque_blob_compatibility_scope: OpaqueBlobCompatibilityScope {
            bind_to_upstream: true,
            key: None,
        },
        upstream_data: Some(Value::from(id)),
        rerank_target: None,
        decision_target: None,
        options: UpstreamOptionValues::default(),
        option_overrides: None,
    }
}

fn number(object: &Map<String, Value>, key: &str) -> Option<f64> {
    read_finite(object.get(key)?)
}

fn text(object: &Map<String, Value>, key: &str) -> Option<String> {
    let text = object.get(key)?.as_str()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// `parseLimits`: Floway's `limits`, or the `limit` of models.dev.
fn limits(model: &Map<String, Value>) -> ModelLimits {
    let object = |key: &str| model.get(key).and_then(Value::as_object);
    let native = object("limits");
    let other = object("limit").filter(|limit| number(limit, "context").is_some());
    let limit = |name: &str, other_name: &str| {
        let stated = native.and_then(|native| number(native, name));
        stated.or_else(|| other.and_then(|other| number(other, other_name)))
    };
    ModelLimits {
        max_output_tokens: limit("max_output_tokens", "output"),
        max_context_window_tokens: limit("max_context_window_tokens", "context"),
        max_prompt_tokens: limit("max_prompt_tokens", "input"),
    }
}

/// `parseRawModel`.
fn listed_model(value: &Value) -> Option<ListedModel> {
    let entry = value.as_object()?;
    let id = entry.get("id")?.as_str().filter(|id| !id.is_empty())?;
    // Both unix seconds and an ISO time may be there.
    let created_at = || date::parse(&text(entry, "created_at")?);
    let created_at = || Some(created_at()?.div_euclid(1000) as f64);
    let pricing = pricing_field(entry.get("pricing"), "pricing").ok().flatten();
    let generation = generation_field(entry.get("generation"), id).ok().flatten();
    let scope = opaque_blob_compatibility_scope_field(entry.get("opaqueBlobCompatibilityScope"), id);
    let mut model = UpstreamModel {
        display_name: text(entry, "display_name").or_else(|| text(entry, "name")),
        owned_by: text(entry, "owned_by"),
        created: number(entry, "created").or_else(created_at),
        limits: limits(entry),
        pricing: pricing.filter(|pricing| pricing.entries.iter().all(|entry| !entry.rates.is_empty())),
        generation,
        ..unbound(id)
    };
    if let Ok(Some(scope)) = scope {
        model.opaque_blob_compatibility_scope = scope;
    }
    let kind = entry.get("kind").and_then(|kind| parse_model_kind(kind, "").ok());
    Some(ListedModel { model, kind })
}

/// `parseGeminiModel`. The name is `models/` and the id, and the context is
/// stated as separate limits of input and output.
/// <https://ai.google.dev/api/models#Model>
fn listed_gemini_model(value: &Value) -> Option<ListedModel> {
    let entry = value.as_object()?;
    let name = entry.get("name")?.as_str()?;
    let id = name.strip_prefix("models/").unwrap_or(name);
    let methods = entry.get("supportedGenerationMethods").and_then(Value::as_array);
    let is_generative = methods.is_none_or(|methods| methods.iter().any(|method| method == "generateContent"));
    if id.is_empty() || !is_generative {
        return None;
    }
    let input = number(entry, "inputTokenLimit");
    let model = UpstreamModel {
        display_name: text(entry, "displayName"),
        limits: ModelLimits {
            max_output_tokens: number(entry, "outputTokenLimit"),
            max_context_window_tokens: input,
            max_prompt_tokens: input,
        },
        ..unbound(id)
    };
    Some(ListedModel { model, kind: None })
}

struct Page {
    models: Vec<ListedModel>,
    next_page_token: Option<String>,
}

/// `parseCustomModelsPage`.
/// <https://ai.google.dev/api/models#method:-models.list>
fn page(listing: &Value) -> Option<Page> {
    let listing = listing.as_object()?;
    let entries = |key: &str| listing.get(key).and_then(Value::as_array);
    if let Some(models) = entries("models") {
        return Some(Page {
            models: models.iter().filter_map(listed_gemini_model).collect(),
            next_page_token: text(listing, "nextPageToken"),
        });
    }
    Some(Page {
        models: entries("data")?.iter().filter_map(listed_model).collect(),
        next_page_token: None,
    })
}

/// `customFetchModels`: the request for a page.
fn listing_request(config: &CustomUpstreamConfig, page_token: Option<&str>) -> FetchRequest {
    let fetch = &config.models_fetch;
    let mut path = fetch.endpoint.clone().unwrap_or_else(|| "/v1/models".to_owned());
    if let Some(token) = page_token {
        path.push(if path.contains('?') { '&' } else { '?' });
        path += &format!("pageToken={}", encode_uri_component(token));
    }
    let key = config.api_key.clone();
    let headers = match fetch.auth_style {
        _ if key.is_empty() => Vec::new(),
        CustomAuthStyle::Bearer => vec![("Authorization".to_owned(), format!("Bearer {key}"))],
        CustomAuthStyle::XApiKey => vec![
            ("x-api-key".to_owned(), key),
            ("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned()),
        ],
        CustomAuthStyle::XGoogApiKey => vec![("x-goog-api-key".to_owned(), key)],
    };
    FetchRequest {
        url: join_base_and_path(&config.base_url, &path),
        method: "GET".to_owned(),
        headers,
        body: None,
    }
}

/// The provider's own listing, every page of it.
pub struct Listing(Vec<ListedModel>);

/// `fetchCustomModels`.
pub async fn fetch_models(config: &CustomUpstreamConfig, fetcher: &dyn Fetcher) -> Result<Listing> {
    let mut models = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let request = listing_request(config, page_token.as_deref());
        let listed = fetch_upstream_models(fetcher.fetch(request), |listing| page(&listing)).await?;
        models.extend(listed.models);
        page_token = listed.next_page_token;
        if page_token.is_none() {
            return Ok(Listing(models));
        }
    }
}

const EMBEDDINGS: ModelEndpoints = ModelEndpoints::of(&[ModelEndpoint::OpenaiEmbeddings]);
const TRANSCRIPTIONS: ModelEndpoints = ModelEndpoints::of(&[ModelEndpoint::OpenaiAudioTranscriptions]);
const IMAGES: ModelEndpoints =
    ModelEndpoints::of(&[ModelEndpoint::OpenaiImagesGenerations, ModelEndpoint::OpenaiImagesEdits]);

/// `autoModelEndpoints`: what a listed model is served by. Those of a
/// generation model are the ones configured, as far as what it says it writes
/// goes with OpenAI's image endpoints.
fn listed_endpoints(listed: &ListedModel, configured: ModelEndpoints) -> ModelEndpoints {
    match listed.kind {
        Some(ModelKind::Embedding) => EMBEDDINGS,
        Some(ModelKind::Transcription) => TRANSCRIPTIONS,
        Some(ModelKind::Generation) => {
            let modalities = listed
                .model
                .generation
                .as_ref()
                .and_then(|info| info.modalities.as_ref());
            let Some(modalities) = modalities else {
                return configured;
            };
            let writes = |modality| modalities.output.contains(&modality);
            if writes(Modality::Image) && !writes(Modality::Text) {
                let can_draw = configured.has_image() || configured.has(ModelEndpoint::GeminiGenerateContent);
                return if can_draw { configured } else { IMAGES };
            }
            if !writes(Modality::Image) && configured.has_text_generation() {
                return configured.iter().filter(|endpoint| !IMAGES.has(*endpoint)).collect();
            }
            configured
        }
        _ => infer_endpoints(&listed.model.id).unwrap_or(configured),
    }
}

/// `autoModelGeneration`.
fn listed_generation(
    stated: Option<GenerationModelInfo>,
    kind: ModelKind,
    endpoints: ModelEndpoints,
) -> Option<GenerationModelInfo> {
    if kind != ModelKind::Generation {
        return None;
    }
    let Some(stated) = stated else {
        let only_draws = endpoints.has_image() && !endpoints.has_text_generation();
        return only_draws.then(|| GenerationModelInfo {
            modalities: Some(Modalities {
                input: vec![Modality::Text, Modality::Image],
                output: vec![Modality::Image],
            }),
            ..GenerationModelInfo::default()
        });
    };
    match &stated.modalities {
        Some(modalities) if validate_output_modalities(endpoints, &modalities.output).is_err() => {
            reconcile_generation(Some(stated), endpoints)
        }
        _ => Some(stated),
    }
}

/// `finalizeCustomModels`, without the models an operator's row stands for.
/// The kind of a rerank or decision model does not tell its protocol, so only
/// such a row can offer one.
pub fn project_listed_models(
    record: &UpstreamRecord,
    config: &CustomUpstreamConfig,
    manual_models: &[UpstreamModelConfig],
    listing: Listing,
) -> Result<Vec<UpstreamModel>> {
    let options = default_options().resolve([Some(&record.option_overrides)])?;
    let is_offered = |listed: &ListedModel| {
        let is_listed_elsewhere = manual_models
            .iter()
            .any(|manual| manual.upstream_model_id == listed.model.id);
        !is_listed_elsewhere && !matches!(listed.kind, Some(ModelKind::Rerank | ModelKind::Decision))
    };
    let offered = listing.0.into_iter().filter(is_offered).map(|listed| {
        let endpoints = listed_endpoints(&listed, config.endpoints);
        let kind = endpoints.kind();
        UpstreamModel {
            generation: listed_generation(listed.model.generation.clone(), kind, endpoints),
            endpoints,
            kind,
            options: options.clone(),
            ..listed.model
        }
    });
    Ok(offered.collect())
}

/// `projectCustomManualModels`.
pub fn project_manual_models(
    record: &UpstreamRecord,
    manual_models: &[UpstreamModelConfig],
) -> Result<Vec<UpstreamModel>> {
    custom_config(record)?;
    let models = manual_models.iter().map(|manual| {
        let layers = [Some(&record.option_overrides), manual.option_overrides.as_ref()];
        let unbound = unbound(&manual.upstream_model_id);
        let kind = manual.endpoints.kind();
        Ok(UpstreamModel {
            id: manual.public_model_id().to_owned(),
            display_name: manual.display_name.clone(),
            limits: manual.limits.unwrap_or_default(),
            kind,
            pricing: manual.pricing.clone(),
            generation: manual.generation.clone().filter(|_| kind == ModelKind::Generation),
            endpoints: manual.endpoints,
            opaque_blob_compatibility_scope: manual
                .opaque_blob_compatibility_scope
                .clone()
                .unwrap_or(unbound.opaque_blob_compatibility_scope.clone()),
            rerank_target: manual.rerank_target.clone(),
            decision_target: manual.decision_target.clone(),
            options: default_options().resolve(layers)?,
            ..unbound
        })
    });
    models.collect()
}

/// `geminiModelIdOf`: the id of a model the listing may name `models/<id>`.
pub fn gemini_model_id(upstream_model_id: &str) -> Result<&str> {
    let id = upstream_model_id.strip_prefix("models/").unwrap_or(upstream_model_id);
    if trim(id).is_empty() {
        anyhow::bail!("Invalid Gemini upstream model id: {}", Value::from(upstream_model_id));
    }
    Ok(id)
}
