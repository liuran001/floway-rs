//! Port of `upstreams/ollama/runtime/src/config.ts`.
//!
//! An upstream is ollama.com or somebody's own server. `/v1/models` says
//! nothing of what a model can do and of its context, so the catalog comes from
//! Ollama's own `/api/tags` and `/api/show`; those do not tell transcription
//! models either, which only an operator's row can offer.
//! <https://github.com/ollama/ollama/blob/573386c35eac76124ffce571f4b0fefa0a7fe13c/server/routes.go#L1909-L1922>

use floway_json::string::trim;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field};
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Value, json};
use url::Url;

use crate::KIND;

/// `OllamaUpstreamConfig`.
#[derive(Clone, PartialEq, Eq)]
pub struct OllamaUpstreamConfig {
    pub base_url: String,
    /// ollama.com wants one, private servers mostly do not.
    pub api_key: Option<String>,
    /// Whether this is an account at ollama.com, whose usage can be read. The
    /// URL does not tell: the operator may reach either by a domain of their
    /// own.
    pub cloud_usage: bool,
}

impl OllamaUpstreamConfig {
    /// `isOllamaUsageEnabled`.
    pub fn has_usage(&self) -> bool {
        self.cloud_usage && self.api_key.is_some()
    }

    /// The configuration as it is stored.
    pub fn to_config(&self) -> Value {
        let mut config = json!({ "baseUrl": self.base_url });
        if let Some(api_key) = &self.api_key {
            config["apiKey"] = api_key.as_str().into();
        }
        config["cloudUsage"] = self.cloud_usage.into();
        config
    }
}

fn malformed<T>(reason: &str) -> Result<T, ValidationError> {
    Err(ValidationError(format!("Malformed ollama upstream config: {reason}")))
}

/// `validateOllamaManualModels`.
pub fn validate_ollama_manual_models(value: Option<&Value>) -> Result<Vec<UpstreamModelConfig>, ValidationError> {
    let none = Value::Array(Vec::new());
    let models = models_field(value.filter(|value| !value.is_null()).or(Some(&none)), KIND)?;
    if models
        .iter()
        .any(|model| model.kind == ModelKind::Rerank || model.endpoints.kind() == ModelKind::Rerank)
    {
        return malformed("rerank models require a custom upstream");
    }
    // Ollama's decision models speak System One and nothing else.
    if models.iter().any(|model| model.decision_target.is_some()) {
        return malformed("decision target is not configurable on this upstream");
    }
    Ok(models)
}

fn base_url_field(value: Option<&Value>) -> Result<String, ValidationError> {
    let text = trim(value.and_then(Value::as_str).unwrap_or_default());
    if text.is_empty() {
        return malformed("baseUrl must be a non-empty string");
    }
    let is_http = |url: Url| matches!(url.scheme(), "http" | "https");
    if !Url::parse(text).is_ok_and(is_http) {
        return malformed("baseUrl must be an http(s) URL");
    }
    Ok(text.to_owned())
}

/// `parseOllamaUpstreamConfig`.
pub fn parse_ollama_upstream_config(config: &Value) -> Result<OllamaUpstreamConfig, ValidationError> {
    let Some(config) = config.as_object() else {
        return malformed("config must be an object");
    };
    let api_key = match config.get("apiKey") {
        None | Some(Value::Null) => None,
        Some(Value::String(key)) => Some(trim(key)).filter(|key| !key.is_empty()).map(str::to_owned),
        Some(_) => return malformed("apiKey must be a string"),
    };
    Ok(OllamaUpstreamConfig {
        base_url: base_url_field(config.get("baseUrl"))?,
        api_key,
        // Stored rows have it since `0078_ollama_cloud_usage.sql`.
        cloud_usage: match config.get("cloudUsage") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(is_cloud)) => *is_cloud,
            Some(_) => return malformed("cloudUsage must be a boolean"),
        },
    })
}

/// `assertOllamaUpstreamRecord`: the configuration of a record of this kind.
pub fn ollama_config(record: &UpstreamRecord) -> Result<OllamaUpstreamConfig, ValidationError> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected ollama upstream record, got {}",
            record.kind
        )));
    }
    parse_ollama_upstream_config(&record.config)
}
