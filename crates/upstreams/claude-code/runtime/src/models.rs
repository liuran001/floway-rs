//! Claude Code `/v1/models` fetching and catalog projection. Port of
//! `upstreams/claude-code/runtime/src/models.ts`.

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders};
use floway_json::{parse_as_js, read_finite};
use floway_upstream_runtime::client_profiles::claude_code::CLAUDE_CODE_HEADERS_SONNET_OPUS;
use floway_upstream_runtime::models_fetch::UpstreamModelsUnavailableError;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{
    BudgetTokens, GenerationModelInfo, Modalities, Modality, ModelLimits, OpaqueBlobCompatibilityScope, Reasoning,
    ReasoningEffort, UpstreamModel,
};
use floway_upstream_shared::options::UpstreamOptionValues;
use serde_json::{Map, Value, json};

use crate::constants::{ANTHROPIC_MODELS_ENDPOINT, OAUTH_BETA_TOKEN};
use crate::pricing::pricing_for_public_model;

/// Anthropic extended-thinking minimum `budget_tokens`.
/// <https://docs.claude.com/en/docs/build-with-claude/extended-thinking#technical-considerations-for-thinking-budgets>
/// <https://github.com/anthropics/anthropic-sdk-python/blob/main/src/anthropic/types/thinking_config_enabled_param.py>
const ANTHROPIC_THINKING_BUDGET_MIN: f64 = 1024.0;

#[derive(Debug, Clone, Default)]
pub struct ThinkingTypesCapabilities {
    pub enabled: Option<bool>,
    pub adaptive: Option<bool>,
    /// <https://github.com/anthropics/anthropic-sdk-typescript/blob/bd0947d98665dabee7932e46e961d84e5fd3ece0/src/resources/models.ts#L345-L377>
    pub disabled: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct EffortCapabilities {
    pub supported: bool,
    pub levels: Vec<(String, bool)>,
}

#[derive(Debug, Clone, Default)]
pub struct ApiModelCapabilities {
    pub image_input: Option<bool>,
    pub thinking_types: Option<ThinkingTypesCapabilities>,
    pub effort: Option<EffortCapabilities>,
}

#[derive(Debug, Clone)]
pub struct ClaudeCodeApiModel {
    pub id: String,
    pub display_name: String,
    pub max_input_tokens: f64,
    pub max_output_tokens: Option<f64>,
    pub capabilities: Option<ApiModelCapabilities>,
}

fn supported_flag(obj: &Map<String, Value>, key: &str) -> Option<bool> {
    obj.get(key)
        .and_then(Value::as_object)
        .and_then(|sub| sub.get("supported"))
        .and_then(Value::as_bool)
}

fn parse_capabilities(raw: Option<&Value>) -> Option<ApiModelCapabilities> {
    let cap = raw?.as_object()?;
    let mut out = ApiModelCapabilities::default();
    let mut any = false;

    if let Some(supported) = supported_flag(cap, "image_input") {
        out.image_input = Some(supported);
        any = true;
    }

    if let Some(types) = cap
        .get("thinking")
        .and_then(Value::as_object)
        .and_then(|th| th.get("types"))
        .and_then(Value::as_object)
    {
        let parsed = ThinkingTypesCapabilities {
            enabled: supported_flag(types, "enabled"),
            adaptive: supported_flag(types, "adaptive"),
            disabled: supported_flag(types, "disabled"),
        };
        if parsed.enabled.is_some() || parsed.adaptive.is_some() || parsed.disabled.is_some() {
            out.thinking_types = Some(parsed);
            any = true;
        }
    }

    if let Some(eff) = cap.get("effort").and_then(Value::as_object)
        && let Some(supported) = eff.get("supported").and_then(Value::as_bool)
    {
        let mut levels = Vec::new();
        for (level, level_val) in eff {
            if level == "supported" {
                continue;
            }
            if let Some(level_supported) = level_val
                .as_object()
                .and_then(|lv| lv.get("supported"))
                .and_then(Value::as_bool)
            {
                levels.push((level.clone(), level_supported));
            }
        }
        out.effort = Some(EffortCapabilities { supported, levels });
        any = true;
    }

    any.then_some(out)
}

fn assert_api_model(value: &Value) -> Result<ClaudeCodeApiModel> {
    let obj = value
        .as_object()
        .context("Claude Code /v1/models entry is not an object")?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .context("Claude Code /v1/models entry missing id")?
        .to_owned();
    let display_name = obj
        .get("display_name")
        .and_then(Value::as_str)
        .with_context(|| format!("Claude Code /v1/models entry {id} missing display_name"))?
        .to_owned();
    let max_input_tokens = obj
        .get("max_input_tokens")
        .and_then(read_finite)
        .with_context(|| format!("Claude Code /v1/models entry {id} missing max_input_tokens"))?;
    let max_output_tokens = obj.get("max_tokens").and_then(read_finite);
    let capabilities = parse_capabilities(obj.get("capabilities"));
    Ok(ClaudeCodeApiModel {
        id,
        display_name,
        max_input_tokens,
        max_output_tokens,
        capabilities,
    })
}

/// `fetchClaudeCodeModelsList`.
pub async fn fetch_models_list(access_token: &str, fetcher: &dyn Fetcher) -> Result<Vec<ClaudeCodeApiModel>> {
    let mut headers = Vec::with_capacity(CLAUDE_CODE_HEADERS_SONNET_OPUS.len() + 1);
    for &(name, value) in CLAUDE_CODE_HEADERS_SONNET_OPUS {
        if name.eq_ignore_ascii_case("anthropic-beta") {
            let beta = if value.is_empty() {
                OAUTH_BETA_TOKEN.to_owned()
            } else {
                format!("{value},{OAUTH_BETA_TOKEN}")
            };
            headers.push((name.to_owned(), beta));
        } else {
            headers.push((name.to_owned(), value.to_owned()));
        }
    }
    headers.push(("authorization".to_owned(), format!("Bearer {access_token}")));

    let response = fetcher
        .fetch(FetchRequest {
            url: ANTHROPIC_MODELS_ENDPOINT.to_owned(),
            method: "GET".to_owned(),
            headers,
            body: None,
        })
        .await
        .map_err(UpstreamModelsUnavailableError::failed)?;

    let status = response.status;
    let resp_headers = HttpHeaders::from_response(&response.headers);
    let body = response
        .body
        .text()
        .await
        .map_err(UpstreamModelsUnavailableError::failed)?;
    if !(200..300).contains(&status) {
        return Err(UpstreamModelsUnavailableError::answered(status, resp_headers, body).into());
    }
    let parsed = parse_as_js(&body)?;
    let Some(data) = parsed.as_object().and_then(|o| o.get("data")).and_then(Value::as_array) else {
        bail!("Claude Code /v1/models response missing data array");
    };
    data.iter().map(assert_api_model).collect()
}

/// `aliasFromApiId`: strips a trailing `-YYYYMMDD` date suffix.
pub fn alias_from_api_id(api_id: &str) -> &str {
    let bytes = api_id.as_bytes();
    if bytes.len() > 9 && bytes[bytes.len() - 9] == b'-' && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit) {
        &api_id[..bytes.len() - 9]
    } else {
        api_id
    }
}

/// `generationFromCapabilities`.
pub fn generation_from_capabilities(capabilities: Option<&ApiModelCapabilities>) -> Option<GenerationModelInfo> {
    let capabilities = capabilities?;
    let mut generation = GenerationModelInfo::default();

    if capabilities.image_input == Some(true) {
        generation.modalities = Some(Modalities {
            input: vec![Modality::Text, Modality::Image],
            output: vec![Modality::Text],
        });
    }

    let mut reasoning = Reasoning::default();
    if let Some(eff) = &capabilities.effort
        && eff.supported
    {
        let supported_levels: Vec<String> = eff
            .levels
            .iter()
            .filter(|(_, supported)| *supported)
            .map(|(level, _)| level.clone())
            .collect();
        if !supported_levels.is_empty() {
            let default_level = if supported_levels.iter().any(|l| l == "medium") {
                "medium".to_owned()
            } else {
                supported_levels[0].clone()
            };
            reasoning.effort = Some(ReasoningEffort {
                supported: supported_levels,
                default: default_level,
            });
        }
    }

    if let Some(types) = &capabilities.thinking_types {
        if types.enabled == Some(true) {
            reasoning.budget_tokens = Some(BudgetTokens {
                min: Some(ANTHROPIC_THINKING_BUDGET_MIN),
                max: None,
            });
        }
        if types.adaptive == Some(true) {
            reasoning.adaptive = Some(true);
        }
    }

    if reasoning.effort.is_some() || reasoning.budget_tokens.is_some() || reasoning.adaptive.is_some() {
        if capabilities.thinking_types.as_ref().and_then(|t| t.disabled) == Some(true) {
            reasoning.can_disable = Some(true);
        }
        generation.reasoning = Some(reasoning);
    }

    (!generation.is_empty()).then_some(generation)
}

/// Fallback `max_output_tokens` when `/v1/models` omits `max_tokens`.
fn default_max_output_tokens(alias: &str) -> f64 {
    let lower = alias.to_ascii_lowercase();
    if lower.contains("opus-5")
        || lower.contains("sonnet-5")
        || lower.contains("fable-5")
        || lower.contains("mythos-5")
        || lower.contains("opus-4-6")
        || lower.contains("opus-4-7")
        || lower.contains("opus-4-8")
    {
        128_000.0
    } else if lower.contains("sonnet-4")
        || lower.contains("opus-4-5")
        || lower.contains("haiku-4-5")
        || lower.contains("haiku-5")
    {
        64_000.0
    } else if lower.contains("opus-4") {
        32_000.0
    } else {
        8_192.0
    }
}

/// `buildClaudeCodeCatalog`.
pub fn build_catalog(api_models: &[ClaudeCodeApiModel], options: &UpstreamOptionValues) -> Vec<UpstreamModel> {
    api_models
        .iter()
        .map(|api| {
            let alias = alias_from_api_id(&api.id);
            let pricing = pricing_for_public_model(alias);
            let generation = generation_from_capabilities(api.capabilities.as_ref());
            let max_output_tokens = api
                .max_output_tokens
                .filter(|v| *v > 0.0)
                .unwrap_or_else(|| default_max_output_tokens(alias));
            UpstreamModel {
                id: alias.to_owned(),
                upstream_model_id: api.id.clone(),
                display_name: Some(api.display_name.clone()),
                owned_by: Some("anthropic".to_owned()),
                created: None,
                limits: ModelLimits {
                    max_context_window_tokens: Some(api.max_input_tokens),
                    max_output_tokens: Some(max_output_tokens),
                    ..ModelLimits::default()
                },
                kind: ModelKind::Generation,
                pricing,
                generation,
                endpoints: ModelEndpoints::of(&[ModelEndpoint::AnthropicMessages]),
                opaque_blob_compatibility_scope: OpaqueBlobCompatibilityScope {
                    bind_to_upstream: true,
                    key: None,
                },
                upstream_data: Some(json!({ "upstreamModelId": api.id })),
                rerank_target: None,
                decision_target: None,
                options: options.clone(),
                option_overrides: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_aliases_from_api_ids() {
        assert_eq!(alias_from_api_id("claude-sonnet-4-5-20250929"), "claude-sonnet-4-5");
        assert_eq!(alias_from_api_id("claude-opus-4-7"), "claude-opus-4-7");
        assert_eq!(alias_from_api_id("claude-fable-5-2"), "claude-fable-5-2");
    }
}
