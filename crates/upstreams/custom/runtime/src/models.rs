//! Port of `fetch-models.ts` and `models.ts` in `upstreams/custom/runtime/src`.
//!
//! The listing may be OpenAI's (`data` with `created`), Anthropic's (`data`
//! with `created_at`), one of Floway or a superset of these, or Gemini's
//! (`models` with `name`). Each may come in pages, which are followed to the
//! last. A model needs an id; whatever else it states is taken where it is well
//! formed and ignored otherwise.

use std::collections::HashSet;

use anyhow::{Result, anyhow};
use floway_http::{FetchRequest, Fetcher};
use floway_json::string::{encode_uri_component, trim};
use floway_json::{date, read_finite};
use floway_upstream_runtime::models_fetch::{UpstreamModelsUnavailableError, fetch_upstream_models};
use floway_upstream_shared::client_profiles::{ClientProfile, claude_code_client_profile_options};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind, parse_model_kind};
use floway_upstream_shared::model::{
    GenerationModelInfo, Modalities, Modality, ModelLimits, UpstreamModel, reconcile_generation,
    validate_output_modalities,
};
use floway_upstream_shared::model_config::{
    UpstreamModelConfig, generation_field, opaque_blob_compatibility_scope_field, pricing_field,
};
use floway_upstream_shared::record::UpstreamRecord;
use floway_upstream_shared::url::join_base_and_path;
use serde_json::{Map, Value};
use url::form_urlencoded;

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
        ..UpstreamModel::listed(id)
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
        ..UpstreamModel::listed(id)
    };
    Some(ListedModel { model, kind: None })
}

/// Keeps an upstream that misbehaves from having the catalog listed forever.
/// Even at Anthropic's default page size of 20 models, 100 pages accommodates
/// 2,000 models.
const MAX_MODELS_PAGES: usize = 100;

/// `CustomModelsPageCursor`: the query parameter that asks for the next page:
/// `pageToken` of Gemini, `after_id` of Anthropic or `after` of OpenAI.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PageCursor {
    param: &'static str,
    value: String,
}

struct Page {
    models: Vec<ListedModel>,
    next: Option<PageCursor>,
}

/// `cursorParamForDataPage`. OpenAI's list declares `object: "list"` and pages
/// with `after`; Anthropic's has no `object` and pages with `after_id`.
/// <https://docs.anthropic.com/en/api/models-list>
/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/36669d1d1fb1e2fc17c687b97b3cf6291d5ee919/src/core/pagination.ts#L172-L217>
/// <https://platform.openai.com/docs/api-reference/models/list>
/// <https://github.com/openai/openai-node/blob/cfaf336ad1288a2bd5f656a32d595926f117fa05/src/core/pagination.ts#L160-L248>
fn data_cursor_param(listing: &Map<String, Value>, auth_style: CustomAuthStyle) -> &'static str {
    if listing.get("object").is_some_and(|object| object == "list") {
        return "after";
    }
    let is_anthropic =
        auth_style == CustomAuthStyle::XApiKey || listing.contains_key("first_id") || listing.contains_key("last_id");
    if is_anthropic { "after_id" } else { "after" }
}

/// `parseCustomModelsPage`.
/// <https://ai.google.dev/api/models#method:-models.list>
fn page(listing: &Value, auth_style: CustomAuthStyle) -> Option<Page> {
    let listing = listing.as_object()?;
    let entries = |key: &str| listing.get(key).and_then(Value::as_array);
    if let Some(models) = entries("models") {
        return Some(Page {
            models: models.iter().filter_map(listed_gemini_model).collect(),
            next: text(listing, "nextPageToken").map(|value| PageCursor {
                param: "pageToken",
                value,
            }),
        });
    }
    let data = entries("data")?;
    let models: Vec<ListedModel> = data.iter().filter_map(listed_model).collect();
    let has_more = listing.get("has_more") == Some(&Value::Bool(true)) && !data.is_empty();
    let last_id = || text(listing, "last_id").or_else(|| Some(models.last()?.model.id.clone()));
    let next = has_more.then(last_id).flatten().map(|value| PageCursor {
        param: data_cursor_param(listing, auth_style),
        value,
    });
    Some(Page { models, next })
}

/// `withModelsCursor`: `path` with the cursor in its query, in place of one an
/// operator's endpoint already has.
fn with_cursor(path: &str, cursor: &PageCursor) -> String {
    let Some((path, query)) = path.split_once('?') else {
        return format!("{path}?{}={}", cursor.param, encode_uri_component(&cursor.value));
    };
    let mut pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    // As `URLSearchParams.set` does: the first one is replaced, the others go.
    let mut value = Some(cursor.value.clone());
    pairs.retain_mut(|(name, stated)| {
        if name != cursor.param {
            return true;
        }
        value.take().map(|value| *stated = value).is_some()
    });
    pairs.extend(value.map(|value| (cursor.param.to_owned(), value)));
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    format!("{path}?{query}")
}

/// `customFetchModels`: the request for a page.
fn listing_request(config: &CustomUpstreamConfig, cursor: Option<&PageCursor>) -> FetchRequest {
    let fetch = &config.models_fetch;
    let mut path = match &fetch.endpoint {
        Some(endpoint) => endpoint.clone(),
        None => fetch.auth_style.default_models_endpoint().to_owned(),
    };
    if let Some(cursor) = cursor {
        path = with_cursor(&path, cursor);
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
    let mut seen_ids = HashSet::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor: Option<PageCursor> = None;
    let auth_style = config.models_fetch.auth_style;
    for _ in 0..MAX_MODELS_PAGES {
        let request = listing_request(config, cursor.as_ref());
        let listed = fetch_upstream_models(fetcher.fetch(request), |listing| page(&listing, auth_style)).await?;
        let new = |listed: &ListedModel| seen_ids.insert(listed.model.id.clone());
        models.extend(listed.models.into_iter().filter(new));
        let Some(next) = listed.next else {
            return Ok(Listing(models));
        };
        if !seen_cursors.insert(next.clone()) {
            let repeated = anyhow!(
                "Upstream /models pagination repeated cursor {}={}",
                next.param,
                next.value
            );
            return Err(UpstreamModelsUnavailableError::failed(repeated).into());
        }
        cursor = Some(next);
    }
    let endless = anyhow!("Upstream /models pagination exceeded {MAX_MODELS_PAGES} pages");
    Err(UpstreamModelsUnavailableError::failed(endless).into())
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
    let profile = (config.client_profile == Some(ClientProfile::ClaudeCode)).then(claude_code_client_profile_options);
    let options = default_options().resolve([profile.as_ref(), Some(&record.option_overrides)])?;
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
    let config = custom_config(record)?;
    let profile = (config.client_profile == Some(ClientProfile::ClaudeCode)).then(claude_code_client_profile_options);
    let base_defaults = default_options().resolve([profile.as_ref()])?;
    let models = manual_models.iter().map(|manual| {
        Ok(UpstreamModel {
            rerank_target: manual.rerank_target.clone(),
            decision_target: manual.decision_target.clone(),
            ..manual.project(&base_defaults, &record.option_overrides)?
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
