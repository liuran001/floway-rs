//! Port of `gateway/data-plane/src/models/pi-catalog.ts`.

use anyhow::{Context as _, Result, ensure};
use floway_gateway_agent_setup::PiThinkingLevelMap;
use floway_gateway_contracts::public_models::PublicModel;
use floway_json::{Json, JsonObject, json, json_object};
use floway_pricing::{BillingMetric, PriceVector};
use floway_upstream_shared::model::Reasoning;
use serde_json::Value;

use super::{input_without_audio, rate_per_million, supports_text_chat};

// Pi's documented defaults of a model whose limits are unknown.
// <https://github.com/earendil-works/pi/blob/1cedd32724abfcb0915f76cc61b6827e2c16dbad/packages/coding-agent/src/core/provider-composer.ts#L232-L247>
const DEFAULT_CONTEXT_WINDOW: f64 = 128_000.0;
const DEFAULT_MAX_TOKENS: f64 = 16_384.0;

/// `piCostRates`.
fn cost_rates(rates: &PriceVector) -> Result<JsonObject> {
    Ok(json_object!(
        "input": rate_per_million(rates, BillingMetric::InputTokens)?,
        "output": rate_per_million(rates, BillingMetric::OutputTokens)?,
        "cacheRead": rate_per_million(rates, BillingMetric::InputCacheReadTokens)?,
        "cacheWrite": rate_per_million(rates, BillingMetric::InputCacheWriteTokens)?,
    ))
}

/// `piCost`: the base rates, and those that only a number of input tokens
/// selects.
fn cost(model: &PublicModel) -> Result<JsonObject> {
    let Some(pricing) = &model.pricing else {
        return cost_rates(&PriceVector::default());
    };
    let selector = |selector: &Option<Value>| {
        selector
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let mut tiers = Vec::new();
    let mut base = None;
    for entry in &pricing.entries {
        let selector = selector(&entry.selector);
        if selector.is_empty() {
            base = base.or(Some(&entry.rates));
        }
        let threshold = selector.get("inputTokens").filter(|_| selector.len() == 1);
        if let Some(threshold) = threshold.and_then(Value::as_object) {
            let value = threshold.get("value").and_then(Value::as_f64);
            let value = value.context("a pricing threshold has no value")?;
            let is_included = threshold.get("operator").and_then(Value::as_str) == Some("gte");
            tiers.push((if is_included { value - 1.0 } else { value }, &entry.rates));
        }
    }
    tiers.sort_by(|(left, _), (right, _)| left.total_cmp(right));
    let tiers = tiers.into_iter().map(|(above, rates)| {
        let rates = cost_rates(rates)?;
        Ok(json!({ ..&rates, "inputTokensAbove": above }))
    });
    let tiers: Vec<Json> = tiers.collect::<Result<_>>()?;
    let base = cost_rates(base.context("the pricing has no base entry")?)?;
    Ok(json_object!(..&base, "tiers"?: (!tiers.is_empty()).then_some(tiers)))
}

/// `piReasoning`.
fn reasoning_fields(model_id: &str, reasoning: Option<&Reasoning>, max_tokens: f64) -> Result<JsonObject> {
    let map = PiThinkingLevelMap::new(reasoning, model_id)?;
    let has_efforts = reasoning
        .and_then(|reasoning| reasoning.effort.as_ref())
        .is_some_and(|effort| !effort.supported.is_empty());
    let budget = reasoning.and_then(|reasoning| reasoning.budget_tokens);
    let is_adaptive = reasoning.is_some_and(|reasoning| reasoning.adaptive == Some(true));

    // Native Anthropic uses these budgets of Pi's. Each is kept within what
    // the catalog declares.
    // <https://github.com/earendil-works/pi/blob/1cedd32724abfcb0915f76cc61b6827e2c16dbad/packages/ai/src/api/simple-options.ts>
    let mut budgets = None;
    if let Some(budget) = budget {
        let floor = budget.min.unwrap_or(1024.0).max(1024.0);
        let ceiling = budget.max.unwrap_or(max_tokens).min(max_tokens - 1024.0);
        ensure!(
            ceiling >= floor,
            "Pi cannot fit the declared reasoning budget and answer tokens for model {model_id}"
        );
        let presets = [
            ("minimal", 1024.0),
            ("low", 2048.0),
            ("medium", 8192.0),
            ("high", 16384.0),
        ];
        let presets = presets.map(|(level, tokens)| (level, Json::from(ceiling.min(floor.max(tokens)))));
        budgets = Some(Json::object(presets));
    }
    let overrides = (budget.is_some() && has_efforts && !is_adaptive).then(|| {
        let levels = map.iter().filter(|(level, _)| *level != "off");
        Json::object(levels.filter_map(|(level, effort)| Some((level, Json::from(effort?)))))
    });
    let levels = map
        .iter()
        .map(|(level, effort)| (level, effort.map_or(Json::Null, Json::from)));
    // With adaptive thinking, Pi derives an effort from the chosen slot. A
    // slot that only switches thinking on must not make up an effort or erase
    // the configuration of the output format.
    // <https://github.com/earendil-works/pi/blob/1cedd32724abfcb0915f76cc61b6827e2c16dbad/packages/ai/src/api/anthropic-messages.ts#L950-L957>
    Ok(json_object!(
        "reasoning": has_efforts || budget.is_some() || is_adaptive,
        "thinkingLevelMap": Json::object(levels),
        "thinkingBudgets"?: budgets,
        "effortOverrides"?: overrides,
        "payloadRemovals"?: (is_adaptive && !has_efforts).then(|| json!([json!(["output_config", "effort"])])),
        "compat"?: is_adaptive.then(|| json!({ "forceAdaptiveThinking": true })),
    ))
}

/// `toPiCatalog`, for a gateway at `base`.
pub fn to_pi_catalog(models: &[PublicModel], base: &str, provider: &str) -> Result<Json> {
    let mut listed = Vec::new();
    for model in models.iter().filter(|model| supports_text_chat(model)) {
        let input = input_without_audio(model);
        if input.is_empty() {
            continue;
        }
        let reasoning = model
            .generation
            .as_ref()
            .and_then(|generation| generation.reasoning.as_ref());
        let is_native =
            reasoning.is_some_and(|reasoning| reasoning.budget_tokens.is_some() || reasoning.adaptive == Some(true));
        let max_tokens = model.limits.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
        let name = if model.display_name.is_empty() {
            &model.id
        } else {
            &model.display_name
        };
        listed.push(json!({
            "id": model.id.as_str(),
            "name": name.as_str(),
            "provider": provider,
            "api": if is_native { "anthropic-messages" } else { "openai-responses" },
            "baseUrl": if is_native { base.to_owned() } else { format!("{base}/v1") },
            ..&reasoning_fields(&model.id, reasoning, max_tokens)?,
            "input": input,
            "contextWindow": model.limits.max_context_window_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            "maxTokens": max_tokens,
            "cost": cost(model)?,
        }));
    }
    Ok(json!({ "models": listed }))
}

/// How Pi names itself when it lists models and when it calls them.
/// <https://github.com/earendil-works/pi/blob/1cedd32724abfcb0915f76cc61b6827e2c16dbad/packages/coding-agent/src/utils/pi-user-agent.ts#L1-L4>
/// <https://github.com/earendil-works/pi/blob/1cedd32724abfcb0915f76cc61b6827e2c16dbad/packages/ai/src/utils/pi-user-agent.ts#L17-L19>
pub fn is_pi_user_agent(user_agent: &str) -> bool {
    user_agent.starts_with("pi/") || user_agent.starts_with("pi (")
}
