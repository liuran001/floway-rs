//! Port of `gateway/data-plane/src/models/omp-catalog.ts`.

use anyhow::{Context as _, Result, anyhow, bail};
use floway_gateway_contracts::public_models::{PublicModel, PublicModelsResponse};
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_pricing::{BillingMetric, PriceVector};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};
use floway_upstream_shared::model::{Modality, Reasoning, effective_output_modalities};
use serde_json::Value;

use super::{input_without_audio, rate_per_million, supports_text_chat};

/// <https://github.com/can1357/oh-my-pi/blob/40e9368ef0458fd9073329cdff4174895f91bc6b/packages/catalog/src/effort.ts>
const EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// OMP's native Anthropic dispatcher reads the budgets of a call, not those of
/// the model. Its documented presets are kept within the reported bounds.
/// <https://github.com/can1357/oh-my-pi/blob/40e9368ef0458fd9073329cdff4174895f91bc6b/packages/ai/src/stream.ts#L1601-L1608>
/// <https://github.com/can1357/oh-my-pi/blob/40e9368ef0458fd9073329cdff4174895f91bc6b/packages/ai/src/stream.ts#L1880-L1882>
const BUDGET_PRESETS: [(&str, f64); 6] = [
    ("minimal", 1024.0),
    ("low", 4096.0),
    ("medium", 8192.0),
    ("high", 16384.0),
    ("xhigh", 32768.0),
    ("max", 32768.0),
];

/// What OMP keeps for the answer when a budget for reasoning shares
/// `max_tokens`.
/// <https://github.com/can1357/oh-my-pi/blob/40e9368ef0458fd9073329cdff4174895f91bc6b/packages/ai/src/stream.ts#L1920-L1928>
const OUTPUT_BUDGET_BUFFER: f64 = 4000.0;

// The defaults of a model that is registered by hand in OMP. Stating them
// keeps it from taking the caps of a bundled model with the same id.
// <https://github.com/can1357/oh-my-pi/blob/40e9368ef0458fd9073329cdff4174895f91bc6b/packages/coding-agent/src/config/custom-models.ts#L143-L144>
const DEFAULT_CONTEXT_WINDOW: f64 = 128_000.0;
const DEFAULT_MAX_TOKENS: f64 = 16_384.0;

/// <https://github.com/can1357/oh-my-pi/blob/40e9368ef0458fd9073329cdff4174895f91bc6b/packages/utils/src/dirs.ts#L33-L37>
pub fn is_omp_user_agent(user_agent: &str) -> bool {
    user_agent.starts_with("omp/")
}

struct Thinking {
    json: JsonObject,
    /// The slots that stand for an effort of another name.
    effort_map: Option<Json>,
}

/// `thinkingFor`.
fn thinking_for(reasoning: Option<&Reasoning>) -> Result<Option<Thinking>> {
    let Some(reasoning) = reasoning else { return Ok(None) };
    let has_budget = reasoning.budget_tokens.is_some();
    let is_adaptive = reasoning.adaptive == Some(true);
    // Each slot that is used, with the effort it stands for upstream.
    let mut slots: Vec<(&str, &str)> = Vec::new();
    if let Some(declared) = &reasoning.effort {
        let mut wire: Vec<&str> = Vec::new();
        for effort in &declared.supported {
            if !wire.contains(&effort.as_str()) {
                wire.push(effort);
            }
        }
        if wire.len() > EFFORTS.len() {
            bail!("OMP supports at most six selectable reasoning efforts.");
        }
        let named = EFFORTS.into_iter().filter(|effort| wire.contains(effort));
        slots.extend(named.map(|effort| (effort, effort)));
        let default = declared.default.as_str();
        let stands = |slots: &[(&str, &str)], effort: &str| slots.iter().any(|(_, wire)| *wire == effort);
        let is_used = |slots: &[(&str, &str)], slot: &str| slots.iter().any(|(used, _)| *used == slot);
        if wire.contains(&default) && !stands(&slots, default) && !is_used(&slots, "medium") {
            slots.push(("medium", default));
        }
        for effort in wire {
            if !stands(&slots, effort) {
                let free = EFFORTS.into_iter().find(|slot| !is_used(&slots, slot));
                slots.push((free.expect("there are as many slots as efforts"), effort));
            }
        }
    }
    let stands_for = |slot: &str| slots.iter().find(|(used, _)| *used == slot).map(|(_, wire)| *wire);
    let efforts: Vec<&str> = match &reasoning.effort {
        Some(_) => EFFORTS.into_iter().filter(|slot| stands_for(slot).is_some()).collect(),
        None if is_adaptive => vec!["high"],
        None if has_budget => EFFORTS.to_vec(),
        None => Vec::new(),
    };
    if efforts.is_empty() {
        return Ok(None);
    }
    let default = reasoning.effort.as_ref().and_then(|declared| {
        let mut slots = efforts.iter();
        slots.find(|slot| stands_for(slot) == Some(&declared.default)).copied()
    });
    let renamed: Vec<_> = slots.iter().filter(|(slot, wire)| slot != wire).collect();
    let effort_map =
        (!renamed.is_empty()).then(|| Json::object(renamed.iter().map(|(slot, wire)| (*slot, Json::from(*wire)))));
    let mode = match (is_adaptive, has_budget, &reasoning.effort) {
        (true, ..) => "anthropic-adaptive",
        (false, true, None) => "budget",
        (false, true, Some(_)) => "anthropic-budget-effort",
        (false, false, _) => "effort",
    };
    let json = json_object!(
        "mode": mode,
        "efforts": efforts.into_iter().map(Json::from).collect::<Vec<_>>(),
        "defaultLevel"?: default,
        "effortMap"?: effort_map.clone(),
        "requiresEffort": reasoning.can_disable != Some(true),
    );
    Ok(Some(Thinking { json, effort_map }))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Chat,
    Embedding,
    Image,
}

/// `ompKindFor`.
fn kind_of(model: &PublicModel) -> Option<Kind> {
    if model.kind == ModelKind::Embedding {
        return Some(Kind::Embedding);
    }
    if supports_text_chat(model) {
        return Some(Kind::Chat);
    }
    // Only a generation model has any.
    let output = effective_output_modalities(model.kind, model.endpoints, model.generation.as_ref());
    let has_image = model.endpoints.has_image() || model.endpoints.has(ModelEndpoint::GeminiGenerateContent);
    (output.contains(&Modality::Image) && has_image).then_some(Kind::Image)
}

struct OmpModel {
    json: JsonObject,
    kind: Kind,
    max_tokens: f64,
}

/// `toOmpModel`. OMP registers these declarations as they are: its generic
/// discovery of OpenAI models drops prices and reasoning controls.
/// <https://github.com/can1357/oh-my-pi/blob/40e9368ef0458fd9073329cdff4174895f91bc6b/packages/coding-agent/src/config/custom-models.ts#L65-L163>
fn to_omp_model(model: &PublicModel, provider: &str) -> Result<Option<OmpModel>> {
    let Some(kind) = kind_of(model) else { return Ok(None) };
    let input = input_without_audio(model);
    if input.is_empty() {
        return Ok(None);
    }
    let generation = model.generation.as_ref();
    let reasoning = generation
        .and_then(|generation| generation.reasoning.as_ref())
        .filter(|_| kind == Kind::Chat);
    let thinking = thinking_for(reasoning).map_err(|error| {
        let message = format!("Cannot adapt OMP model {}: {error}", Value::from(model.id.as_str()));
        error.context(message)
    })?;
    let no_rates = PriceVector::default();
    let rates = match &model.pricing {
        None => &no_rates,
        Some(pricing) => {
            let is_base = |selector: &Option<Value>| {
                selector
                    .as_ref()
                    .is_none_or(|selector| selector.as_object().is_some_and(serde_json::Map::is_empty))
            };
            let base = pricing.entries.iter().find(|entry| is_base(&entry.selector));
            &base.context("the pricing has no base entry")?.rates
        }
    };
    let rate = |metric| rate_per_million(rates, metric);
    let max_tokens = model.limits.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    let (kind_name, api) = match kind {
        Kind::Chat => ("chat", format!("floway:{provider}")),
        Kind::Embedding => ("embedding", "openai-embeddings".to_owned()),
        Kind::Image => ("image", "openai-images".to_owned()),
    };
    let json = json_object!(
        "id": model.id.as_str(),
        "name": model.display_name.as_str(),
        "kind": kind_name,
        "api": api,
        "reasoning": thinking.is_some(),
        "thinking"?: thinking.as_ref().map(|thinking| thinking.json.clone()),
        "input": input,
        "contextWindow": model.limits.max_context_window_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW),
        "maxTokens": max_tokens,
        "cost": json!({
            "input": rate(BillingMetric::InputTokens)?,
            "output": rate(BillingMetric::OutputTokens)?,
            "cacheRead": rate(BillingMetric::InputCacheReadTokens)?,
            "cacheWrite": rate(BillingMetric::InputCacheWriteTokens)?,
        }),
        "compat": json!({
            "supportsReasoningEffort": reasoning.is_some_and(|reasoning| reasoning.effort.is_some()),
            "supportsDeveloperRole": true,
            "supportsStore": false,
            "supportsImageDetailOriginal"?: generation.and_then(|generation| generation.image_detail_original),
            "reasoningEffortMap"?: thinking.and_then(|thinking| thinking.effort_map),
        }),
    );
    Ok(Some(OmpModel { json, kind, max_tokens }))
}

/// `toOmpCatalog`.
pub fn to_omp_catalog(response: &PublicModelsResponse, gateway: &str, provider: &str) -> Result<Json> {
    let mut models = Vec::new();
    let (mut wire_apis, mut stream_options, mut payload_removals) =
        (JsonObject::new(), JsonObject::new(), JsonObject::new());
    for model in &response.data {
        let Some(mut projected) = to_omp_model(model, provider)? else {
            continue;
        };
        if projected.kind == Kind::Chat {
            let reasoning = model
                .generation
                .as_ref()
                .and_then(|generation| generation.reasoning.as_ref());
            let is_adaptive = reasoning.is_some_and(|reasoning| reasoning.adaptive == Some(true));
            let has_effort = reasoning.is_some_and(|reasoning| reasoning.effort.is_some());
            let budget = reasoning.and_then(|reasoning| reasoning.budget_tokens);
            let removals = if is_adaptive && !has_effort {
                json!([json!(["output_config", "effort"])])
            } else {
                json!([])
            };
            payload_removals.set(&model.id, removals);
            let is_native = budget.is_some() || is_adaptive;
            wire_apis.set(
                &model.id,
                if is_native {
                    "anthropic-messages"
                } else {
                    "openai-responses"
                },
            );
            projected.json.set(
                "baseUrl",
                if is_native {
                    gateway.to_owned()
                } else {
                    format!("{gateway}/v1")
                },
            );
            let mut budgets = None;
            if let Some(budget) = budget {
                let most = budget
                    .max
                    .unwrap_or(f64::INFINITY)
                    .min(projected.max_tokens - OUTPUT_BUDGET_BUFFER);
                if most < 1024.0 || budget.min.is_some_and(|least| least > most) {
                    return Err(anyhow!(
                        "Cannot adapt OMP model {}: reasoning budget does not fit its output limit.",
                        Value::from(model.id.as_str())
                    ));
                }
                let least = budget.min.unwrap_or(0.0);
                let presets = BUDGET_PRESETS.map(|(effort, tokens)| (effort, Json::from(most.min(least.max(tokens)))));
                budgets = Some(Json::object(presets));
            }
            stream_options.set(&model.id, json!({ "thinkingBudgets"?: budgets }));
        }
        models.push(projected.json.into());
    }
    Ok(json!({
        "api": format!("floway:{provider}"),
        "models": Json::array(models),
        "wireApis": wire_apis,
        "streamOptions": stream_options,
        "payloadRemovals": payload_removals,
    }))
}
