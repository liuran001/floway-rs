//! Port of `upstreams/custom/runtime/src/config.ts`.

use std::collections::BTreeMap;

use floway_json::read_finite;
use floway_json::string::trim;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::client_profiles::{CLIENT_PROFILES, ClientProfile};
use floway_upstream_shared::endpoints::ModelEndpoints;
use floway_upstream_shared::model_config::{UpstreamModelConfig, endpoints_field, models_field};
use floway_upstream_shared::record::UpstreamRecord;
use floway_upstream_shared::url::validate_upstream_path;
use serde_json::{Value, json};
use url::Url;

use crate::KIND;
use crate::ingress_header_rules::{IngressHeaderNameIssue, ingress_header_name_issue, is_ingress_header_value};

/// `CUSTOM_OPENAI_RESPONSES_RETENTION_MAX_SECONDS`.
pub const RESPONSES_RETENTION_MAX_SECONDS: i64 = 10 * 365 * 24 * 60 * 60;

/// The paths an operator may replace, by the names of the configuration.
/// Counting tokens and compaction follow their parents, and the path of the
/// listing belongs to `modelsFetch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CustomPath {
    Completions,
    ChatCompletions,
    Responses,
    Messages,
    /// Gemini's actions on a model follow the collection of models. `v1beta`
    /// is the version current SDKs use.
    GeminiModels,
    Embeddings,
    AlphaSearch,
    ImagesGenerations,
    ImagesEdits,
    AudioTranscriptions,
}

impl CustomPath {
    /// The name in the configuration, and the path without an override.
    const ALL: [(&str, Self, &str); 10] = [
        ("/completions", Self::Completions, "/v1/completions"),
        ("/chat/completions", Self::ChatCompletions, "/v1/chat/completions"),
        ("/responses", Self::Responses, "/v1/responses"),
        ("/messages", Self::Messages, "/v1/messages"),
        ("/v1beta/models", Self::GeminiModels, "/v1beta/models"),
        ("/embeddings", Self::Embeddings, "/v1/embeddings"),
        ("/alpha/search", Self::AlphaSearch, "/v1/alpha/search"),
        ("/images/generations", Self::ImagesGenerations, "/v1/images/generations"),
        ("/images/edits", Self::ImagesEdits, "/v1/images/edits"),
        (
            "/audio/transcriptions",
            Self::AudioTranscriptions,
            "/v1/audio/transcriptions",
        ),
    ];
}

/// The header a credential goes into: `authorization` for `Bearer`, else the
/// one named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomAuthStyle {
    Bearer,
    XApiKey,
    XGoogApiKey,
}

impl CustomAuthStyle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::XApiKey => "x-api-key",
            Self::XGoogApiKey => "x-goog-api-key",
        }
    }

    /// `defaultCustomModelsFetchEndpoint` of `upstreams/custom/shared`: Gemini
    /// lists its models under a path of its own, which goes with its header,
    /// while upstreams like OpenAI and Anthropic share one.
    /// <https://ai.google.dev/api/models#method:-models.list>
    pub(crate) fn default_models_endpoint(self) -> &'static str {
        match self {
            Self::XGoogApiKey => "/v1beta/models",
            Self::Bearer | Self::XApiKey => "/v1/models",
        }
    }
}

/// Whether the provider's listing is asked, how and where. It has no protocol
/// that would tell the header of the credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomModelsFetch {
    pub enabled: bool,
    pub auth_style: CustomAuthStyle,
    pub endpoint: Option<String>,
}

/// One value the upstream gets under a header: the operator's own, on every
/// request, or with `None` what the client sent. A name may have several
/// rules, whose values are sent in the order of the rules, but only one that
/// passes the client's on. A header without a rule reaches no upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressHeaderRule {
    pub key: String,
    pub value: Option<String>,
}

#[derive(Clone, PartialEq)]
pub struct CustomUpstreamConfig {
    /// Empty for an upstream that asks for none.
    pub api_key: String,
    pub base_url: String,
    pub endpoints: ModelEndpoints,
    pub path_overrides: Option<BTreeMap<CustomPath, String>>,
    pub client_profile: Option<ClientProfile>,
    pub ingress_headers_rules: Vec<IngressHeaderRule>,
    pub models_fetch: CustomModelsFetch,
    /// How long the upstream promises to keep Responses. With 0 a turn goes on
    /// from an earlier one only on the same WebSocket.
    pub openai_responses_retention_seconds: i64,
    /// Whether turns of a client's WebSocket go over one to the upstream.
    pub openai_responses_web_socket: bool,
}

impl CustomUpstreamConfig {
    /// `pathOverrideFor`.
    pub fn path(&self, path: CustomPath) -> &str {
        match self.path_overrides.as_ref().and_then(|paths| paths.get(&path)) {
            Some(path) => path,
            None => {
                let known = CustomPath::ALL.iter().find(|(_, known, _)| *known == path);
                known.expect("every path is known").2
            }
        }
    }

    /// The configuration as it is stored.
    pub fn to_config(&self) -> Value {
        let mut config = json!({ "apiKey": self.api_key, "baseUrl": self.base_url, "endpoints": self.endpoints });
        if let Some(overrides) = &self.path_overrides {
            let known = CustomPath::ALL.iter();
            let paths =
                known.filter_map(|(name, path, _)| Some(((*name).to_owned(), overrides.get(path)?.clone().into())));
            config["pathOverrides"] = Value::Object(paths.collect());
        }
        if let Some(profile) = self.client_profile {
            config["clientProfile"] = profile.as_str().into();
        }
        let rules = self.ingress_headers_rules.iter();
        config["ingressHeadersRules"] = rules
            .map(|rule| json!({ "key": rule.key, "value": rule.value }))
            .collect();
        let fetch = &self.models_fetch;
        config["modelsFetch"] = json!({ "enabled": fetch.enabled, "authStyle": fetch.auth_style.as_str() });
        if let Some(endpoint) = &fetch.endpoint {
            config["modelsFetch"]["endpoint"] = endpoint.as_str().into();
        }
        config["openaiResponsesRetentionSeconds"] = self.openai_responses_retention_seconds.into();
        config["openaiResponsesWebSocket"] = self.openai_responses_web_socket.into();
        config
    }

    /// `derivedPathFor`.
    pub fn path_under(&self, path: CustomPath, suffix: &str) -> String {
        format!("{}{suffix}", self.path(path).trim_end_matches('/'))
    }
}

type Checked<T> = Result<T, ValidationError>;

fn malformed<T>(reason: impl std::fmt::Display) -> Checked<T> {
    Err(ValidationError(format!("Malformed custom upstream config: {reason}")))
}

fn ingress_header_rule(rule: &Value, index: usize) -> Checked<IngressHeaderRule> {
    let at = format!("ingressHeadersRules[{index}]");
    let object = rule
        .as_object()
        .filter(|rule| rule.keys().all(|key| key == "key" || key == "value"));
    let Some(object) = object else {
        return malformed(format_args!("{at} must contain only key and value"));
    };
    let invalid_name = || malformed(format_args!("{at}.key must be a valid HTTP header name"));
    let Some(key) = object.get("key").and_then(Value::as_str) else {
        return invalid_name();
    };
    let key = trim(key).to_lowercase();
    match ingress_header_name_issue(&key) {
        None => {}
        Some(IngressHeaderNameIssue::Invalid) => return invalid_name(),
        Some(IngressHeaderNameIssue::AnthropicMessagesOwned) => {
            return malformed(format_args!(
                "{at}.key {key} is owned by the Anthropic Messages protocol"
            ));
        }
        Some(IngressHeaderNameIssue::TransportOwned) => {
            return malformed(format_args!("{at}.key {key} is owned by the HTTP transport"));
        }
    }
    let value = match object.get("value") {
        Some(Value::Null) => None,
        Some(Value::String(value)) if is_ingress_header_value(value) => {
            Some(value.trim_matches([' ', '\t']).to_owned())
        }
        Some(Value::String(_)) => return malformed(format_args!("{at}.value is not a valid HTTP header value")),
        _ => return malformed(format_args!("{at}.value must be a string or null")),
    };
    Ok(IngressHeaderRule { key, value })
}

fn ingress_header_rules(value: Option<&Value>) -> Checked<Vec<IngressHeaderRule>> {
    let Some(entries) = value.and_then(Value::as_array) else {
        return malformed("ingressHeadersRules must be an array");
    };
    let mut rules: Vec<IngressHeaderRule> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let rule = ingress_header_rule(entry, index)?;
        if rule.value.is_none() && rules.contains(&rule) {
            return malformed(format_args!(
                "ingressHeadersRules passes {} through more than once",
                rule.key
            ));
        }
        rules.push(rule);
    }
    Ok(rules)
}

fn base_url(value: Option<&Value>) -> Checked<String> {
    let text = value.and_then(Value::as_str).map(trim).filter(|text| !text.is_empty());
    let Some(text) = text else {
        return malformed("baseUrl must be a non-empty string");
    };
    match Url::parse(text) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(text.to_owned()),
        _ => malformed("baseUrl must be an http(s) URL"),
    }
}

fn upstream_path(value: &Value, field: &str) -> Checked<String> {
    validate_upstream_path(value, field).or_else(malformed)
}

fn path_overrides(value: &Value) -> Checked<BTreeMap<CustomPath, String>> {
    let Some(entries) = value.as_object() else {
        return malformed("pathOverrides must be an object");
    };
    let entries = entries.iter().map(|(name, path)| {
        let Some((_, known, _)) = CustomPath::ALL.iter().find(|(known, ..)| known == name) else {
            return malformed(format_args!("unsupported pathOverrides key {name}"));
        };
        Ok((*known, upstream_path(path, &format!("pathOverrides.{name}"))?))
    });
    entries.collect()
}

/// Configurations older than the toggle ask for the listing with a bearer
/// token.
fn models_fetch(value: Option<&Value>) -> Checked<CustomModelsFetch> {
    let Some(value) = value else {
        return Ok(CustomModelsFetch {
            enabled: true,
            auth_style: CustomAuthStyle::Bearer,
            endpoint: None,
        });
    };
    let Some(fetch) = value.as_object() else {
        return malformed("modelsFetch must be an object");
    };
    let Some(enabled) = fetch.get("enabled").and_then(Value::as_bool) else {
        return malformed("modelsFetch.enabled must be a boolean");
    };
    let auth_style = match fetch.get("authStyle").and_then(Value::as_str) {
        Some("bearer") => CustomAuthStyle::Bearer,
        Some("x-api-key") => CustomAuthStyle::XApiKey,
        Some("x-goog-api-key") => CustomAuthStyle::XGoogApiKey,
        _ => return malformed("modelsFetch.authStyle must be \"bearer\", \"x-api-key\", or \"x-goog-api-key\""),
    };
    let endpoint = fetch
        .get("endpoint")
        .filter(|endpoint| !endpoint.is_null() && endpoint.as_str() != Some(""));
    let endpoint = endpoint.map(|endpoint| upstream_path(endpoint, "modelsFetch.endpoint"));
    Ok(CustomModelsFetch {
        enabled,
        auth_style,
        endpoint: endpoint.transpose()?,
    })
}

fn retention_seconds(value: Option<&Value>) -> Checked<i64> {
    let Some(value) = value else { return Ok(0) };
    let max = RESPONSES_RETENTION_MAX_SECONDS;
    match read_finite(value).filter(|seconds| seconds.fract() == 0.0 && (0.0..=max as f64).contains(seconds)) {
        Some(seconds) => Ok(seconds as i64),
        None => malformed(format_args!(
            "openaiResponsesRetentionSeconds must be an integer between 0 and {max}"
        )),
    }
}

/// `validateCustomManualModels`.
pub fn validate_custom_manual_models(value: Option<&Value>) -> Checked<Vec<UpstreamModelConfig>> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        value => models_field(value, KIND),
    }
}

/// `parseCustomUpstreamConfig`.
pub fn parse_custom_upstream_config(config: &Value) -> Checked<CustomUpstreamConfig> {
    let Some(config) = config.as_object() else {
        return malformed("config must be an object");
    };
    let Some(api_key) = config.get("apiKey").and_then(Value::as_str) else {
        return malformed("apiKey must be a string");
    };
    Ok(CustomUpstreamConfig {
        api_key: trim(api_key).to_owned(),
        base_url: base_url(config.get("baseUrl"))?,
        endpoints: endpoints_field(config.get("endpoints"), "custom upstream config: endpoints", true)?,
        path_overrides: config.get("pathOverrides").map(path_overrides).transpose()?,
        client_profile: match config.get("clientProfile") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => match ClientProfile::from_name(name) {
                Some(profile) => Some(profile),
                None => {
                    return malformed(format_args!(
                        "clientProfile must be one of {}",
                        CLIENT_PROFILES.join(", ")
                    ));
                }
            },
            Some(_) => {
                return malformed(format_args!(
                    "clientProfile must be one of {}",
                    CLIENT_PROFILES.join(", ")
                ));
            }
        },
        ingress_headers_rules: ingress_header_rules(config.get("ingressHeadersRules"))?,
        models_fetch: models_fetch(config.get("modelsFetch"))?,
        openai_responses_retention_seconds: retention_seconds(config.get("openaiResponsesRetentionSeconds"))?,
        openai_responses_web_socket: match config.get("openaiResponsesWebSocket") {
            None => false,
            Some(Value::Bool(enabled)) => *enabled,
            Some(_) => return malformed("openaiResponsesWebSocket must be a boolean"),
        },
    })
}

/// `assertCustomUpstreamRecord`: the configuration of a record of this kind.
pub fn custom_config(record: &UpstreamRecord) -> Checked<CustomUpstreamConfig> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected custom upstream record, got {}",
            record.kind
        )));
    }
    parse_custom_upstream_config(&record.config)
}
