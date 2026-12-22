//! The operator's choice of backend. Port of `gateway/web-search/src/config.ts`.

use floway_gateway_contracts::web_search::WebSearchBackendName;
use floway_gateway_repo::Repo;
use floway_gateway_repo::settings::{ApiKeySetting, PassthroughOpenAiSearch, WebSearchConfig};
use floway_json::string::trim;
use serde_json::{Map, Value};

pub const DISABLED: &str = "disabled";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidWebSearchConfig(String);

/// `DEFAULT_WEB_SEARCH_CONFIG`.
pub fn default_web_search_config() -> WebSearchConfig {
    let none = || ApiKeySetting { api_key: String::new() };
    WebSearchConfig {
        backend: DISABLED.to_owned(),
        tavily: none(),
        microsoft_web_iq: none(),
        jina: none(),
        passthrough_open_ai_search: PassthroughOpenAiSearch {
            enabled: false,
            upstream_id: String::new(),
            model: String::new(),
        },
    }
}

/// `parseWebSearchConfigStrict`: a damaged configuration is an error, not a
/// disabled search.
pub fn parse_web_search_config(input: &Value) -> Result<WebSearchConfig, InvalidWebSearchConfig> {
    let invalid = |message: String| Err(InvalidWebSearchConfig(message));
    let Value::Object(input) = input else {
        return invalid("search config must be a JSON object".to_owned());
    };
    let backend = input.get("backend");
    let known = backend
        .and_then(Value::as_str)
        .filter(|name| *name == DISABLED || name.parse::<WebSearchBackendName>().is_ok());
    let Some(known) = known else {
        let names = WebSearchBackendName::ALL.map(WebSearchBackendName::as_str);
        let allowed: Vec<_> = std::iter::once(DISABLED)
            .chain(names)
            .map(|name| format!("'{name}'"))
            .collect();
        let got = backend.map_or_else(|| "undefined".to_owned(), Value::to_string);
        return invalid(format!(
            "search config backend must be one of {}, got {got}",
            allowed.join(", ")
        ));
    };
    let object = |name: &str| -> Result<&Map<String, Value>, InvalidWebSearchConfig> {
        let value = input.get(name).and_then(Value::as_object);
        value.ok_or_else(|| InvalidWebSearchConfig(format!("search config {name} must be an object")))
    };
    let api_key = |name: &str| match object(name)?.get("apiKey").and_then(Value::as_str) {
        Some(key) => Ok(ApiKeySetting {
            api_key: trim(key).to_owned(),
        }),
        None => Err(InvalidWebSearchConfig(format!(
            "search config {name}.apiKey must be a string"
        ))),
    };
    let tavily = api_key("tavily")?;
    let microsoft_web_iq = api_key("microsoftWebIq")?;
    let jina = api_key("jina")?;
    let passthrough = object("passthroughOpenAiSearch")?;
    let text = |name: &str| passthrough.get(name).and_then(Value::as_str).map(trim);
    let enabled = passthrough.get("enabled").and_then(Value::as_bool);
    let (Some(enabled), Some(upstream_id), Some(model)) = (enabled, text("upstreamId"), text("model")) else {
        return invalid("search config passthroughOpenAiSearch must contain enabled, upstreamId, and model".to_owned());
    };
    if enabled && (upstream_id.is_empty() || model.is_empty()) {
        return invalid("enabled OpenAI search passthrough requires an upstream and model".to_owned());
    }
    Ok(WebSearchConfig {
        backend: known.to_owned(),
        tavily,
        microsoft_web_iq,
        jina,
        passthrough_open_ai_search: PassthroughOpenAiSearch {
            enabled,
            upstream_id: upstream_id.to_owned(),
            model: model.to_owned(),
        },
    })
}

pub async fn load_web_search_config(repo: &Repo) -> anyhow::Result<WebSearchConfig> {
    let stored = repo.call(|repo| repo.web_search_config().get()).await?;
    Ok(parse_web_search_config(&stored)?)
}

/// `saveWebSearchConfig`: what was saved, or why not.
pub async fn save_web_search_config(
    repo: &Repo,
    config: &Value,
) -> anyhow::Result<Result<WebSearchConfig, InvalidWebSearchConfig>> {
    let parsed = match parse_web_search_config(config) {
        Ok(parsed) => parsed,
        Err(error) => return Ok(Err(error)),
    };
    let saved = parsed.clone();
    repo.call(move |repo| repo.web_search_config().save(&saved)).await?;
    Ok(Ok(parsed))
}
