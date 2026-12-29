//! The operator's models, port of `upstreams/cloudflare/runtime/src/models.ts`,
//! and, of this server only, those that Workers AI lists.
//!
//! The listing has the hosted models (`@cf/…`) alone. Those of other providers
//! are billed to the account's credits, so the operator states the ones to
//! offer.

use std::collections::HashSet;

use anyhow::Result;
use floway_http::{FetchRequest, Fetcher};
use floway_json::{date, js_number_string, read_finite};
use floway_pricing::{
    BillingMetric, ModelPricing, divide_decimal_string, multiply_decimal_strings, token_base_pricing,
};
use floway_protocols::decision::DecisionProtocol;
use floway_protocols::rerank::RerankProtocol;
use floway_upstream_runtime::models_fetch::fetch_upstream_models;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{
    DecisionTarget, GenerationModelInfo, Modalities, Modality, Reasoning, ReasoningEffort, RerankTarget, UpstreamModel,
};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Value, json};

use crate::pipelines::{account_url, takes_images};
use crate::{CloudflareUpstreamConfig, cloudflare_config, default_options};

/// What the answers of rerankers are rewritten to.
pub const RERANK_PROTOCOL: RerankProtocol = RerankProtocol::CohereV2;

/// `projectCloudflareModels`.
pub fn project_manual_models(
    record: &UpstreamRecord,
    manual_models: &[UpstreamModelConfig],
) -> Result<Vec<UpstreamModel>> {
    cloudflare_config(record)?;
    let models = manual_models.iter().map(|manual| {
        Ok(UpstreamModel {
            upstream_data: Some(json!({ "upstreamModelId": manual.upstream_model_id })),
            ..manual.project(&default_options(), &record.option_overrides)?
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
    let config = cloudflare_config(record)?;
    let mut models = project_manual_models(record, manual_models)?;
    if !config.lists_models {
        return Ok(models);
    }
    let options = default_options().resolve([Some(&record.option_overrides)])?;
    let is_stated = |id: &str| manual_models.iter().any(|manual| manual.upstream_model_id == id);
    let mut taken: HashSet<String> = models.iter().map(|model| model.id.clone()).collect();
    for listed in fetch_listing(&config, fetcher).await? {
        if let Some(model) = project(&listed).filter(|model| !is_stated(&model.upstream_model_id)) {
            let id = public_id(&model.upstream_model_id, &taken).to_owned();
            taken.insert(id.clone());
            models.push(UpstreamModel {
                id,
                options: options.clone(),
                ..model
            });
        }
    }
    Ok(models)
}

/// What clients call a listed model: `glm-5.3` for `@cf/zai-org/glm-5.3`, as
/// other upstreams of the same model do, unless another one is called so.
fn public_id<'i>(id: &'i str, taken: &HashSet<String>) -> &'i str {
    let name = id.rsplit('/').next().unwrap_or(id);
    if taken.contains(name) { id } else { name }
}

const PAGE_SIZE: usize = 100;

/// Workers AI has fewer than a hundred models.
const MAX_PAGES: usize = 20;

/// Every page of the listing. How many models a page may have at most is not
/// documented, so the last page is the one that brings nothing new.
/// <https://developers.cloudflare.com/api/resources/ai/subresources/models/methods/list/>
async fn fetch_listing(config: &CloudflareUpstreamConfig, fetcher: &dyn Fetcher) -> Result<Vec<Value>> {
    let mut models: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for page in 1..=MAX_PAGES {
        let request = FetchRequest {
            url: account_url(config, &format!("/models/search?per_page={PAGE_SIZE}&page={page}")),
            method: "GET".to_owned(),
            headers: vec![("Authorization".to_owned(), format!("Bearer {}", config.api_key))],
            body: None,
        };
        let listed = fetch_upstream_models(fetcher.fetch(request), |listing| {
            listing.get("result")?.as_array().cloned()
        });
        let count = models.len();
        for model in listed.await? {
            if let Some(name) = model["name"].as_str()
                && seen.insert(name.to_owned())
            {
                models.push(model);
            }
        }
        if models.len() == count {
            break;
        }
    }
    Ok(models)
}

/// What a listed model is served by, or `None` if by nothing that Floway has:
/// speech synthesis, translation, classification, and models that only take a
/// WebSocket.
///
/// `gpt-oss` is offered for Chat Completions alone, as Workers AI does not
/// stream its Responses.
fn endpoints(id: &str, task: &str) -> Option<ModelEndpoints> {
    let name = id.rsplit('/').next().unwrap_or(id);
    let endpoint = match task {
        // Clef answers typed questions and Clairic extracts values.
        // https://developers.cloudflare.com/workers-ai/concepts/decision-models/
        // https://developers.cloudflare.com/workers-ai/concepts/extraction-models/
        "Text Generation" if name.starts_with("clairic") => return None,
        "Text Generation" if name.starts_with("clef") => ModelEndpoint::Decision,
        "Text Generation" => ModelEndpoint::OpenaiChatCompletions,
        "Text Embeddings" | "Multimodal Embeddings" => ModelEndpoint::OpenaiEmbeddings,
        "Text Classification" if name.contains("reranker") => ModelEndpoint::Rerank,
        "Automatic Speech Recognition" if id != "@cf/deepgram/flux" => ModelEndpoint::OpenaiAudioTranscriptions,
        "Text-to-Image" if takes_images(id) => {
            return Some(ModelEndpoints::of(&[
                ModelEndpoint::OpenaiImagesGenerations,
                ModelEndpoint::OpenaiImagesEdits,
            ]));
        }
        "Text-to-Image" => ModelEndpoint::OpenaiImagesGenerations,
        _ => return None,
    };
    Some(ModelEndpoints::of(&[endpoint]))
}

/// The value of a property. Most are strings, whatever they state.
fn property<'v>(model: &'v Value, id: &str) -> Option<&'v Value> {
    let properties = model["properties"].as_array()?;
    let property = properties.iter().find(|property| property["property_id"] == id)?;
    property.get("value")
}

fn is_true(value: Option<&Value>) -> bool {
    value.is_some_and(|value| value == "true" || value == &Value::Bool(true))
}

fn number(value: &Value) -> Option<f64> {
    let number = match value.as_str() {
        Some(text) => text.parse().ok(),
        None => read_finite(value),
    };
    number.filter(|number: &f64| number.is_finite() && *number > 0.0)
}

/// The rates in US dollars for what Floway counts. Of images it counts the
/// tokens, which Workers AI does not state.
fn pricing(model: &Value) -> Option<ModelPricing> {
    let mut rates = Vec::new();
    for price in property(model, "price")?.as_array()? {
        let rate = read_finite(&price["price"]).filter(|rate| *rate >= 0.0);
        let Some(rate) = rate.and_then(js_number_string).filter(|_| price["currency"] == "USD") else {
            continue;
        };
        rates.push(match price["unit"].as_str() {
            Some("per M input tokens") => (BillingMetric::InputTokens, rate),
            Some("per M cached input tokens") => (BillingMetric::InputCacheReadTokens, rate),
            Some("per M output tokens") => (BillingMetric::OutputTokens, rate),
            // Rates are taken for a million units.
            Some("per audio minute") => {
                let million_minutes = multiply_decimal_strings(&rate, "1000000").ok()?;
                let million_seconds = divide_decimal_string(&million_minutes, "60").ok()?;
                (BillingMetric::InputAudioSeconds, million_seconds)
            }
            _ => continue,
        });
    }
    let rates: Vec<_> = rates.iter().map(|(metric, rate)| (*metric, rate.as_str())).collect();
    token_base_pricing(&rates).ok()
}

/// The effort `none` is said by `can_disable`.
fn reasoning(model: &Value) -> Option<Reasoning> {
    if !is_true(property(model, "reasoning")) {
        return None;
    }
    let stated = property(model, "reasoning_effort");
    let effort = stated.and_then(|stated| {
        let supported = stated["supported_efforts"].as_array()?.iter().filter_map(Value::as_str);
        let supported = supported.filter(|effort| *effort != "none").map(str::to_owned);
        let effort = ReasoningEffort {
            supported: supported.collect(),
            default: stated["default_effort"].as_str()?.to_owned(),
        };
        effort.supported.contains(&effort.default).then_some(effort)
    });
    Some(Reasoning {
        effort,
        can_disable: stated
            .and_then(|stated| stated["mandatory"].as_bool())
            .map(|is_mandatory| !is_mandatory),
        ..Reasoning::default()
    })
}

fn generation(model: &Value, endpoints: ModelEndpoints) -> Option<GenerationModelInfo> {
    let is_drawing = endpoints.has_image();
    let sees = endpoints.has(ModelEndpoint::OpenaiImagesEdits) || is_true(property(model, "vision"));
    let modalities = (is_drawing || sees).then(|| Modalities {
        input: match sees {
            true => vec![Modality::Text, Modality::Image],
            false => vec![Modality::Text],
        },
        output: vec![if is_drawing { Modality::Image } else { Modality::Text }],
    });
    let info = GenerationModelInfo {
        modalities,
        image_detail_original: None,
        reasoning: reasoning(model),
    };
    (!info.is_empty()).then_some(info)
}

/// A listed model, without its options. The reference leaves the shape of the
/// listing open; the models in Cloudflare's own documentation have it.
/// <https://github.com/cloudflare/cloudflare-docs/tree/production/src/content/workers-ai-models>
fn project(listed: &Value) -> Option<UpstreamModel> {
    if listed["deprecated"] == true {
        return None;
    }
    let id = listed["name"].as_str().filter(|name| name.starts_with('@'))?;
    let endpoints = endpoints(id, listed["task"]["name"].as_str()?)?;
    let kind = endpoints.kind();
    // Such as "2025-08-05 10:27:29.131", in UTC.
    let created_at = listed["created_at"].as_str().map(|time| time.replacen(' ', "T", 1));
    let created_at = created_at.and_then(|time| date::parse(&time));
    let mut model = UpstreamModel {
        owned_by: id.split('/').nth(1).map(str::to_owned),
        created: created_at.map(|ms| ms.div_euclid(1000) as f64),
        kind,
        endpoints,
        pricing: pricing(listed),
        generation: generation(listed, endpoints).filter(|_| kind == ModelKind::Generation),
        rerank_target: (kind == ModelKind::Rerank).then_some(RerankTarget {
            protocol: RERANK_PROTOCOL,
            path: None,
        }),
        decision_target: (kind == ModelKind::Decision).then_some(DecisionTarget {
            protocol: DecisionProtocol::TypesafeSystemone,
            path: None,
        }),
        upstream_data: Some(json!({ "upstreamModelId": id })),
        ..UpstreamModel::listed(id)
    };
    model.limits.max_context_window_tokens = property(listed, "context_window").and_then(number);
    model.limits.max_prompt_tokens = property(listed, "max_input_tokens").and_then(number);
    Some(model)
}
