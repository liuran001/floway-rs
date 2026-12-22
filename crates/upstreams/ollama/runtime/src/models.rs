//! The models a server has and those the operator states. Port of
//! `fetch-models.ts`, `generation-from-raw.ts` and `models.ts` in
//! `upstreams/ollama/runtime/src`.

use anyhow::Result;
use floway_http::Fetcher;
use floway_json::{date, parse_as_js, read_finite};
use floway_protocols::decision::DecisionProtocol;
use floway_upstream_runtime::models_fetch::fetch_upstream_models;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{
    DecisionTarget, GenerationModelInfo, Modalities, Modality, Reasoning, ReasoningEffort, UpstreamModel,
};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamRecord;
use futures_util::future::join_all;
use serde_json::{Map, Value, json};

use crate::config::{OllamaUpstreamConfig, ollama_config};
use crate::pricing::pricing_for_model;
use crate::{api, default_options};

struct Tag {
    name: String,
    modified_at: Option<f64>,
}

/// `OllamaRawModel`.
struct ListedModel {
    tag: Tag,
    capabilities: Vec<String>,
    context_length: Option<f64>,
}

impl ListedModel {
    fn can(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|own| own == capability)
    }
}

/// `parseTagsResponse`.
fn tags(listing: &Value) -> Option<Vec<Tag>> {
    let models = listing.as_object()?.get("models")?.as_array()?;
    let tag = |model: &Value| {
        let text = |key: &str| model.get(key)?.as_str().filter(|text| !text.is_empty());
        let modified_at = text("modified_at").and_then(date::parse);
        Some(Tag {
            name: text("name")?.to_owned(),
            modified_at: modified_at.map(|ms| ms.div_euclid(1000) as f64),
        })
    };
    Some(models.iter().filter_map(tag).collect())
}

/// `findArchSuffixedNumber`. The keys start with the architecture (`gptoss`,
/// `qwen3moe`, `kimi-k2`); those that start with `general` say nothing of it.
fn context_length(info: &Map<String, Value>) -> Option<f64> {
    info.iter()
        .filter(|(key, _)| !key.starts_with("general.") && key.ends_with(".context_length"))
        .filter_map(|(_, value)| read_finite(value))
        .find(|length| *length > 0.0)
}

/// `fetchShowForTag`. A model that cannot be shown is left out; that does not
/// spoil the listing.
async fn show(config: &OllamaUpstreamConfig, fetcher: &dyn Fetcher, tag: Tag) -> Option<ListedModel> {
    let body = json!({ "name": tag.name });
    let response = api::fetch(config, "/api/show", Some(body), None, fetcher).await.ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let shown = parse_as_js(&response.body.text().await.ok()?).ok()?;
    let shown = shown.as_object()?;
    let capabilities = shown.get("capabilities").and_then(Value::as_array);
    let capabilities = capabilities.into_iter().flatten().filter_map(Value::as_str);
    Some(ListedModel {
        tag,
        capabilities: capabilities.map(str::to_owned).collect(),
        context_length: shown
            .get("model_info")
            .and_then(Value::as_object)
            .and_then(context_length),
    })
}

/// `generationFromOllamaRaw`. Only gpt-oss makes something of the level of
/// effort; the others know thinking or not. Nothing tells which a model is, so
/// all are said to take levels, and an operator's row may say otherwise.
fn generation(model: &ListedModel) -> Option<GenerationModelInfo> {
    let info = GenerationModelInfo {
        image_detail_original: None,
        modalities: model.can("vision").then(|| Modalities {
            input: vec![Modality::Text, Modality::Image],
            output: vec![Modality::Text],
        }),
        reasoning: model.can("thinking").then(|| Reasoning {
            effort: Some(ReasoningEffort {
                supported: ["low", "medium", "high"].map(str::to_owned).to_vec(),
                default: "medium".to_owned(),
            }),
            ..Reasoning::default()
        }),
    };
    (!info.is_empty()).then_some(info)
}

const GENERATION: ModelEndpoints = ModelEndpoints::of(&[
    ModelEndpoint::OpenaiCompletions,
    ModelEndpoint::OpenaiChatCompletions,
    ModelEndpoint::OpenaiResponses,
    ModelEndpoint::AnthropicMessages,
]);

/// Ollama's decision models speak System One and nothing else.
/// <https://docs.ollama.com/capabilities/decision>
fn decision_target(kind: ModelKind) -> Option<DecisionTarget> {
    (kind == ModelKind::Decision).then_some(DecisionTarget {
        protocol: DecisionProtocol::TypesafeSystemone,
        path: None,
    })
}

/// `projectOllamaManualModels`.
pub fn project_manual_models(
    record: &UpstreamRecord,
    manual_models: &[UpstreamModelConfig],
) -> Result<Vec<UpstreamModel>> {
    ollama_config(record)?;
    let models = manual_models.iter().map(|manual| {
        let model = manual.project(&default_options(), &record.option_overrides)?;
        let known = || pricing_for_model(&manual.upstream_model_id);
        Ok(UpstreamModel {
            decision_target: decision_target(model.kind),
            pricing: model.pricing.or_else(known),
            ..model
        })
    });
    models.collect()
}

/// `getOllamaModels`: the operator's rows, and the models of the server that
/// none of them stands for.
pub async fn get_models(
    record: &UpstreamRecord,
    manual_models: &[UpstreamModelConfig],
    fetcher: &dyn Fetcher,
) -> Result<Vec<UpstreamModel>> {
    let config = ollama_config(record)?;
    let options = default_options().resolve([Some(&record.option_overrides)])?;
    let listing = api::fetch(&config, "/api/tags", None, None, fetcher);
    let tags = fetch_upstream_models(listing, |listing| tags(&listing)).await?;
    let shown = join_all(tags.into_iter().map(|tag| show(&config, fetcher, tag))).await;
    let mut models = project_manual_models(record, manual_models)?;
    for listed in shown.into_iter().flatten() {
        let id = &listed.tag.name;
        if manual_models.iter().any(|manual| manual.upstream_model_id == *id) {
            continue;
        }
        let endpoints = if listed.can("embedding") {
            ModelEndpoints::of(&[ModelEndpoint::OpenaiEmbeddings])
        } else if listed.can("decision") {
            ModelEndpoints::of(&[ModelEndpoint::Decision])
        } else {
            GENERATION
        };
        let kind = endpoints.kind();
        let mut model = UpstreamModel {
            owned_by: Some("ollama".to_owned()),
            created: listed.tag.modified_at,
            kind,
            endpoints,
            pricing: pricing_for_model(id),
            generation: generation(&listed).filter(|_| kind == ModelKind::Generation),
            decision_target: decision_target(kind),
            options: options.clone(),
            ..UpstreamModel::listed(id)
        };
        model.limits.max_context_window_tokens = listed.context_length;
        models.push(model);
    }
    Ok(models)
}
