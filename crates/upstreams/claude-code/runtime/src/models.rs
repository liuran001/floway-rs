//! The models of a subscription, as Anthropic lists them for its token. Port of
//! `upstreams/claude-code/runtime/src/models.ts`.

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders};
use floway_json::{parse_as_js, read_finite};
use floway_upstream_runtime::models_fetch::UpstreamModelsUnavailableError;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints};
use floway_upstream_shared::model::{
    BudgetTokens, GenerationModelInfo, Modalities, Modality, Reasoning, ReasoningEffort, UpstreamModel,
};
use floway_upstream_shared::options::UpstreamOptionValues;
use serde_json::{Value, json};

use crate::pipelines::{ANTHROPIC_VERSION, OAUTH_BETA};
use crate::pricing::pricing_for_public_model;

const MODELS_URL: &str = "https://api.anthropic.com/v1/models?limit=100";
const ENDPOINTS: ModelEndpoints = ModelEndpoints::of(&[ModelEndpoint::AnthropicMessages]);

/// The least `budget_tokens` of extended thinking. The most depends on the
/// request.
/// <https://docs.claude.com/en/docs/build-with-claude/extended-thinking#technical-considerations-for-thinking-budgets>
/// <https://github.com/anthropics/anthropic-sdk-python/blob/main/src/anthropic/types/thinking_config_enabled_param.py>
const LEAST_THINKING_BUDGET: f64 = 1024.0;

/// `aliasFromApiId`: models before 4.6 are listed with the date of a release,
/// which their public ids leave out.
fn alias(id: &str) -> &str {
    let undated = id.rsplit_once('-').filter(|(_, date)| {
        let is_date = date.bytes().all(|byte| byte.is_ascii_digit());
        is_date && date.len() == 8
    });
    undated.map_or(id, |(alias, _)| alias)
}

fn is_supported(capability: Option<&Value>) -> bool {
    capability.and_then(|capability| capability.get("supported")) == Some(&Value::Bool(true))
}

/// `parseCapabilities` and `generationFromCapabilities`. What is not known, or
/// stated in another way, is left out.
fn generation(capabilities: Option<&Value>) -> Option<GenerationModelInfo> {
    let capabilities = capabilities?;
    let modalities = is_supported(capabilities.get("image_input")).then(|| Modalities {
        input: vec![Modality::Text, Modality::Image],
        output: vec![Modality::Text],
    });
    let effort = capabilities
        .get("effort")
        .filter(|effort| is_supported(Some(*effort)))
        .and_then(Value::as_object)
        .and_then(|levels| {
            let is_level = |(name, level): &(&String, &Value)| *name != "supported" && is_supported(Some(*level));
            let supported: Vec<_> = levels.iter().filter(is_level).map(|(name, _)| name.clone()).collect();
            let default = match supported.iter().any(|level| level == "medium") {
                true => "medium".to_owned(),
                false => supported.first()?.clone(),
            };
            Some(ReasoningEffort { supported, default })
        });
    // https://github.com/anthropics/anthropic-sdk-typescript/blob/bd0947d98665dabee7932e46e961d84e5fd3ece0/src/resources/models.ts#L345-L377
    let thinks = |kind: &str| {
        let types = capabilities.get("thinking").and_then(|thinking| thinking.get("types"));
        is_supported(types.and_then(|types| types.get(kind))).then_some(true)
    };
    let budget_tokens = thinks("enabled").map(|_| BudgetTokens {
        min: Some(LEAST_THINKING_BUDGET),
        max: None,
    });
    let adaptive = thinks("adaptive");
    let is_reasoning = effort.is_some() || budget_tokens.is_some() || adaptive.is_some();
    let reasoning = is_reasoning.then(|| Reasoning {
        effort,
        budget_tokens,
        adaptive,
        can_disable: thinks("disabled"),
    });
    (modalities.is_some() || reasoning.is_some()).then_some(GenerationModelInfo {
        modalities,
        image_detail_original: None,
        reasoning,
    })
}

/// `assertApiModel` and `buildClaudeCodeCatalog`.
fn listed_model(listed: &Value, options: &UpstreamOptionValues) -> Result<UpstreamModel> {
    if !listed.is_object() && !listed.is_array() {
        bail!("Claude Code /v1/models entry is not an object");
    }
    let text = |key: &str| listed.get(key).and_then(Value::as_str);
    let id = text("id").context("Claude Code /v1/models entry missing id")?;
    let missing = |field: &str| format!("Claude Code /v1/models entry {id} missing {field}");
    let display_name = text("display_name").with_context(|| missing("display_name"))?;
    let context = listed.get("max_input_tokens").and_then(read_finite);
    let context = context.with_context(|| missing("max_input_tokens"))?;
    let alias = alias(id);
    let mut model = UpstreamModel {
        id: alias.to_owned(),
        display_name: Some(display_name.to_owned()),
        owned_by: Some("anthropic".to_owned()),
        endpoints: ENDPOINTS,
        pricing: pricing_for_public_model(alias),
        generation: generation(listed.get("capabilities")),
        upstream_data: Some(json!({ "upstreamModelId": id })),
        options: options.clone(),
        ..UpstreamModel::listed(id)
    };
    model.limits.max_context_window_tokens = Some(context);
    Ok(model)
}

/// `fetchClaudeCodeModelsList`.
pub async fn fetch_models(
    access_token: &str,
    fetcher: &dyn Fetcher,
    options: &UpstreamOptionValues,
) -> Result<Vec<UpstreamModel>> {
    let mut headers = HttpHeaders::new();
    headers.set("accept", "application/json");
    headers.set("anthropic-version", ANTHROPIC_VERSION);
    headers.set("anthropic-beta", OAUTH_BETA);
    headers.set_secret("authorization", format!("Bearer {access_token}"));
    let response = fetcher
        .fetch(FetchRequest {
            url: MODELS_URL.to_owned(),
            method: "GET".to_owned(),
            headers: headers.to_request(),
            body: None,
        })
        .await?;
    let status = response.status;
    let headers = HttpHeaders::from_response(&response.headers);
    let body = response.body.text().await?;
    if !(200..300).contains(&status) {
        return Err(UpstreamModelsUnavailableError::answered(status, headers, body).into());
    }
    let listing = parse_as_js(&body)?;
    let data = listing.get("data").and_then(Value::as_array);
    let data = data.context("Claude Code /v1/models response missing data array")?;
    data.iter().map(|listed| listed_model(listed, options)).collect()
}
