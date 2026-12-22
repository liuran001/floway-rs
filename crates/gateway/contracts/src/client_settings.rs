//! Client settings overrides and their layered resolution. Port of
//! `gateway/contracts/src/client-settings.ts`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const CLIENT_SETTINGS_OVERRIDE_SCOPES: [&str; 3] = ["global", "user", "key"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientSettingsOverrideScope {
    Global,
    User,
    Key,
}

impl ClientSettingsOverrideScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::User => "user",
            Self::Key => "key",
        }
    }
}

/// `ClientSettingsScope`: where a resolved value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientSettingsScope {
    Default,
    Global,
    User,
    Key,
}

impl From<ClientSettingsOverrideScope> for ClientSettingsScope {
    fn from(scope: ClientSettingsOverrideScope) -> Self {
        match scope {
            ClientSettingsOverrideScope::Global => Self::Global,
            ClientSettingsOverrideScope::User => Self::User,
            ClientSettingsOverrideScope::Key => Self::Key,
        }
    }
}

pub const STREAMING_HTTP_PROTOCOLS: [&str; 6] = [
    "openaiResponses",
    "openaiChatCompletions",
    "anthropicMessages",
    "geminiGenerateContent",
    "openaiCompletions",
    "openaiAudioTranscriptions",
];

pub const STREAM_ITEM_SERIALIZATION_VALUES: [&str; 2] = ["auto", "always"];
pub const ANTHROPIC_MESSAGES_CACHE_TTL_VALUES: [&str; 3] = ["off", "5m", "1h"];

pub const OPENAI_RESPONSES_RETENTION_STEP_SECONDS: i64 = 86_400;
pub const OPENAI_RESPONSES_RETENTION_MIN_SECONDS: i64 = OPENAI_RESPONSES_RETENTION_STEP_SECONDS;
pub const OPENAI_RESPONSES_RETENTION_MAX_SECONDS: i64 = 10 * 365 * OPENAI_RESPONSES_RETENTION_STEP_SECONDS;

/// Codex's built-in auto-approval model slug, seeded when switching from Auto
/// to Custom.
/// <https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/model-provider/src/provider.rs#L99>
pub const DEFAULT_CODEX_AUTO_APPROVAL_PATTERN: &str = "codex-auto-review";

fn full_match_regex(pattern: &str) -> Result<regress::Regex, regress::Error> {
    regress::Regex::new(&format!("^(?:{pattern})$"))
}

/// `isValidCodexAutoApprovalPattern`.
pub fn is_valid_codex_auto_approval_pattern(pattern: &str) -> bool {
    !floway_json::string::trim(pattern).is_empty()
        && regress::Regex::new(pattern).is_ok()
        && full_match_regex(pattern).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAutoApprovalMatch {
    pub pattern_index: usize,
    pub slug: String,
}

/// `matchCodexAutoApprovalModel`: the first pattern, in order, that fully
/// matches any slug, with the first slug it matches.
pub fn match_codex_auto_approval_model(slugs: &[String], patterns: &[String]) -> Option<CodexAutoApprovalMatch> {
    for (pattern_index, pattern) in patterns.iter().enumerate() {
        let full_match = full_match_regex(pattern).expect("stored auto-approval patterns are valid");
        if let Some(slug) = slugs.iter().find(|slug| full_match.find(slug).is_some()) {
            return Some(CodexAutoApprovalMatch {
                pattern_index,
                slug: slug.clone(),
            });
        }
    }
    None
}

pub fn select_codex_auto_approval_model(slugs: &[String], patterns: &[String]) -> Option<String> {
    match_codex_auto_approval_model(slugs, patterns).map(|m| m.slug)
}

/// `isOpenAIResponsesRetentionSeconds`.
pub fn is_openai_responses_retention_seconds(value: f64) -> bool {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    value.fract() == 0.0
        && value.abs() <= MAX_SAFE_INTEGER
        && (value == 0.0
            || (value >= OPENAI_RESPONSES_RETENTION_MIN_SECONDS as f64
                && value <= OPENAI_RESPONSES_RETENTION_MAX_SECONDS as f64
                && value % OPENAI_RESPONSES_RETENTION_STEP_SECONDS as f64 == 0.0))
}

/// A per-protocol map in `STREAMING_HTTP_PROTOCOLS` order.
pub type ProtocolValues<T> = Vec<(String, T)>;

/// `ProtocolOverridableOverride<boolean, StreamingHttpProtocol>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyStreamResponseOverride {
    All(bool),
    PerProtocol(ProtocolValues<bool>),
}

impl Serialize for EarlyStreamResponseOverride {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = Map::new();
        match self {
            Self::All(value) => {
                map.insert("mode".into(), "all".into());
                map.insert("value".into(), (*value).into());
            }
            Self::PerProtocol(protocols) => {
                map.insert("mode".into(), "per-protocol".into());
                let protocols: Map<String, Value> = protocols.iter().map(|(p, v)| (p.clone(), (*v).into())).collect();
                map.insert("protocols".into(), Value::Object(protocols));
            }
        }
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EarlyStreamResponseOverride {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A typed value as callers build it: not normalized, so an empty
        // per-protocol map survives until serialization collapses it.
        let value = Value::deserialize(deserializer)?;
        let mode = value.get("mode").and_then(Value::as_str);
        match (mode, value.get("value"), value.get("protocols")) {
            (Some("all"), Some(Value::Bool(v)), _) => Ok(Self::All(*v)),
            (Some("per-protocol"), _, Some(Value::Object(protocols))) => protocols
                .iter()
                .map(|(p, v)| v.as_bool().map(|b| (p.clone(), b)))
                .collect::<Option<_>>()
                .map(Self::PerProtocol)
                .ok_or_else(|| serde::de::Error::custom("per-protocol values must be booleans")),
            _ => Err(serde::de::Error::custom("invalid earlyStreamResponse override")),
        }
    }
}

/// `ClientSettingsOverrides`: absent fields inherit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSettingsOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub randomize_upstreams: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_responses_retention_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub early_stream_response: Option<EarlyStreamResponseOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_item_serialization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_responses_ping_keep_alive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_messages_cache_ttl: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_auto_approval_models: Option<Vec<String>>,
}

impl ClientSettingsOverrides {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A client settings validation failure (`TypeError` in TypeScript).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidClientSettings(pub String);

fn invalid<T>(message: impl Into<String>) -> Result<T, InvalidClientSettings> {
    Err(InvalidClientSettings(message.into()))
}

/// `normalizeProtocolOverridableOverride`: an empty per-protocol map
/// overrides nothing and collapses back to inherit.
fn normalize_protocols(protocols: &ProtocolValues<bool>) -> Option<EarlyStreamResponseOverride> {
    let normalized: ProtocolValues<bool> = STREAMING_HTTP_PROTOCOLS
        .iter()
        .filter_map(|p| {
            protocols
                .iter()
                .find(|(k, _)| k == p)
                .map(|(_, v)| ((*p).to_owned(), *v))
        })
        .collect();
    (!normalized.is_empty()).then_some(EarlyStreamResponseOverride::PerProtocol(normalized))
}

/// `normalizeClientSettingsOverrides`.
pub fn normalize_client_settings_overrides(overrides: &ClientSettingsOverrides) -> ClientSettingsOverrides {
    ClientSettingsOverrides {
        early_stream_response: match &overrides.early_stream_response {
            None => None,
            Some(EarlyStreamResponseOverride::All(v)) => Some(EarlyStreamResponseOverride::All(*v)),
            Some(EarlyStreamResponseOverride::PerProtocol(p)) => normalize_protocols(p),
        },
        ..overrides.clone()
    }
}

fn parse_early_stream_response_override(
    value: &Value,
) -> Result<Option<EarlyStreamResponseOverride>, InvalidClientSettings> {
    let Value::Object(value) = value else {
        return invalid("clientSettings.earlyStreamResponse must be an object");
    };
    match value.get("mode").and_then(Value::as_str) {
        Some("all") => {
            if let Some(key) = value.keys().find(|k| *k != "mode" && *k != "value") {
                return invalid(format!("clientSettings.earlyStreamResponse has unknown field '{key}'"));
            }
            match value.get("value") {
                Some(Value::Bool(v)) => Ok(Some(EarlyStreamResponseOverride::All(*v))),
                _ => invalid("clientSettings.earlyStreamResponse.value must be a boolean"),
            }
        }
        Some("per-protocol") => {
            if let Some(key) = value.keys().find(|k| *k != "mode" && *k != "protocols") {
                return invalid(format!("clientSettings.earlyStreamResponse has unknown field '{key}'"));
            }
            let Some(Value::Object(protocols)) = value.get("protocols") else {
                return invalid("clientSettings.earlyStreamResponse.protocols must be an object");
            };
            let mut parsed = ProtocolValues::new();
            for (protocol, entry) in protocols {
                if !STREAMING_HTTP_PROTOCOLS.contains(&protocol.as_str()) {
                    return invalid(format!(
                        "clientSettings.earlyStreamResponse.protocols has unknown protocol '{protocol}'"
                    ));
                }
                let Value::Bool(entry) = entry else {
                    return invalid(format!(
                        "clientSettings.earlyStreamResponse.protocols.{protocol} must be a boolean"
                    ));
                };
                parsed.push((protocol.clone(), *entry));
            }
            Ok(normalize_protocols(&parsed))
        }
        _ => invalid("clientSettings.earlyStreamResponse.mode must be 'all' or 'per-protocol'"),
    }
}

const KNOWN_CLIENT_SETTINGS_KEYS: [&str; 7] = [
    "randomizeUpstreams",
    "openaiResponsesRetentionSeconds",
    "earlyStreamResponse",
    "streamItemSerialization",
    "openaiResponsesPingKeepAlive",
    "anthropicMessagesCacheTtl",
    "codexAutoApprovalModels",
];

fn optional_bool(record: &Map<String, Value>, key: &str) -> Result<Option<bool>, InvalidClientSettings> {
    match record.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => invalid(format!("clientSettings.{key} must be a boolean")),
    }
}

fn optional_enum(
    record: &Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<String>, InvalidClientSettings> {
    match record.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(Some(s.clone())),
        Some(_) => invalid(format!("clientSettings.{key} must be one of {}", allowed.join(", "))),
    }
}

/// `parseClientSettingsOverrides`.
pub fn parse_client_settings_overrides(value: &Value) -> Result<ClientSettingsOverrides, InvalidClientSettings> {
    let Value::Object(record) = value else {
        return invalid("clientSettings must be an object");
    };
    if let Some(key) = record
        .keys()
        .find(|k| !KNOWN_CLIENT_SETTINGS_KEYS.contains(&k.as_str()))
    {
        return invalid(format!("clientSettings has unknown field '{key}'"));
    }
    let randomize_upstreams = optional_bool(record, "randomizeUpstreams")?;
    let openai_responses_retention_seconds = match record.get("openaiResponsesRetentionSeconds") {
        None => None,
        Some(Value::Number(n)) if n.as_f64().is_some_and(is_openai_responses_retention_seconds) => {
            Some(n.as_f64().expect("checked") as i64)
        }
        Some(_) => {
            return invalid(format!(
                "clientSettings.openaiResponsesRetentionSeconds must be 0 or a whole-day integer from {OPENAI_RESPONSES_RETENTION_MIN_SECONDS} to {OPENAI_RESPONSES_RETENTION_MAX_SECONDS}"
            ));
        }
    };
    let early_stream_response = match record.get("earlyStreamResponse") {
        None => None,
        Some(value) => parse_early_stream_response_override(value)?,
    };
    let stream_item_serialization =
        optional_enum(record, "streamItemSerialization", &STREAM_ITEM_SERIALIZATION_VALUES)?;
    let openai_responses_ping_keep_alive = optional_bool(record, "openaiResponsesPingKeepAlive")?;
    let anthropic_messages_cache_ttl = optional_enum(
        record,
        "anthropicMessagesCacheTtl",
        &ANTHROPIC_MESSAGES_CACHE_TTL_VALUES,
    )?;
    let codex_auto_approval_models = match record.get("codexAutoApprovalModels") {
        None => None,
        Some(Value::Array(items)) => {
            let mut patterns = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                match item {
                    Value::String(pattern) if is_valid_codex_auto_approval_pattern(pattern) => {
                        patterns.push(pattern.clone())
                    }
                    _ => {
                        return invalid(format!(
                            "clientSettings.codexAutoApprovalModels[{index}] must be a non-empty regular expression"
                        ));
                    }
                }
            }
            Some(patterns)
        }
        Some(_) => return invalid("clientSettings.codexAutoApprovalModels must be an array"),
    };
    Ok(ClientSettingsOverrides {
        randomize_upstreams,
        openai_responses_retention_seconds,
        early_stream_response,
        stream_item_serialization,
        openai_responses_ping_keep_alive,
        anthropic_messages_cache_ttl,
        codex_auto_approval_models,
    })
}

/// `serializeClientSettingsOverrides`: `None` when nothing is overridden.
pub fn serialize_client_settings_overrides(overrides: &ClientSettingsOverrides) -> Option<String> {
    let normalized = normalize_client_settings_overrides(overrides);
    (!normalized.is_empty()).then(|| serde_json::to_string(&normalized).expect("overrides serialize"))
}

/// `parseStoredClientSettingsOverrides`.
pub fn parse_stored_client_settings_overrides(
    raw: &str,
    context: &str,
) -> Result<ClientSettingsOverrides, InvalidClientSettings> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| InvalidClientSettings(format!("{context}: clientSettings is not valid JSON")))?;
    parse_client_settings_overrides(&value).map_err(|e| InvalidClientSettings(format!("{context}: {}", e.0)))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedSettingValue<T> {
    pub value: T,
    pub source: ClientSettingsScope,
}

/// `ResolvedProtocolOverridable<boolean, StreamingHttpProtocol>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "mode")]
pub enum ResolvedEarlyStreamResponse {
    #[serde(rename = "all", rename_all = "camelCase")]
    All {
        value: bool,
        source: ClientSettingsScope,
        #[serde(serialize_with = "serialize_by_protocol")]
        by_protocol: ProtocolValues<ResolvedSettingValue<bool>>,
    },
    #[serde(rename = "per-protocol", rename_all = "camelCase")]
    PerProtocol {
        source: ClientSettingsScope,
        #[serde(serialize_with = "serialize_by_protocol")]
        by_protocol: ProtocolValues<ResolvedSettingValue<bool>>,
    },
}

fn serialize_by_protocol<S: serde::Serializer>(
    values: &ProtocolValues<ResolvedSettingValue<bool>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(Some(values.len()))?;
    for (protocol, value) in values {
        map.serialize_entry(protocol, value)?;
    }
    map.end()
}

impl ResolvedEarlyStreamResponse {
    pub fn by_protocol(&self) -> &ProtocolValues<ResolvedSettingValue<bool>> {
        match self {
            Self::All { by_protocol, .. } | Self::PerProtocol { by_protocol, .. } => by_protocol,
        }
    }

    /// The resolved value for one protocol.
    pub fn for_protocol(&self, protocol: &str) -> bool {
        self.by_protocol()
            .iter()
            .find(|(p, _)| p == protocol)
            .map(|(_, v)| v.value)
            .expect("every streaming protocol resolves")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedClientSettings {
    pub randomize_upstreams: ResolvedSettingValue<bool>,
    pub openai_responses_retention_seconds: ResolvedSettingValue<i64>,
    pub early_stream_response: ResolvedEarlyStreamResponse,
    pub stream_item_serialization: ResolvedSettingValue<String>,
    pub openai_responses_ping_keep_alive: ResolvedSettingValue<bool>,
    pub anthropic_messages_cache_ttl: ResolvedSettingValue<String>,
    pub codex_auto_approval_models: ResolvedSettingValue<Vec<String>>,
}

/// `ClientSettingsLayers`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ClientSettingsLayers {
    #[serde(default)]
    pub global: Option<ClientSettingsOverrides>,
    #[serde(default)]
    pub user: Option<ClientSettingsOverrides>,
    #[serde(default)]
    pub key: Option<ClientSettingsOverrides>,
}

impl ClientSettingsLayers {
    fn ordered(&self) -> [(ClientSettingsOverrideScope, Option<&ClientSettingsOverrides>); 3] {
        [
            (ClientSettingsOverrideScope::Global, self.global.as_ref()),
            (ClientSettingsOverrideScope::User, self.user.as_ref()),
            (ClientSettingsOverrideScope::Key, self.key.as_ref()),
        ]
    }

    fn scalar<T: Clone>(
        &self,
        default: T,
        pick: impl Fn(&ClientSettingsOverrides) -> Option<T>,
    ) -> ResolvedSettingValue<T> {
        let mut current = ResolvedSettingValue {
            value: default,
            source: ClientSettingsScope::Default,
        };
        for (scope, layer) in self.ordered() {
            if let Some(value) = layer.and_then(&pick) {
                current = ResolvedSettingValue {
                    value,
                    source: scope.into(),
                };
            }
        }
        current
    }
}

fn uniform(value: bool, source: ClientSettingsScope) -> ResolvedEarlyStreamResponse {
    ResolvedEarlyStreamResponse::All {
        value,
        source,
        by_protocol: STREAMING_HTTP_PROTOCOLS
            .iter()
            .map(|p| ((*p).to_owned(), ResolvedSettingValue { value, source }))
            .collect(),
    }
}

/// `resolveClientSettings`: key over user over global over defaults.
pub fn resolve_client_settings(layers: &ClientSettingsLayers) -> ResolvedClientSettings {
    let mut early = uniform(false, ClientSettingsScope::Default);
    for (scope, layer) in layers.ordered() {
        match layer.and_then(|l| l.early_stream_response.as_ref()) {
            None => {}
            Some(EarlyStreamResponseOverride::All(value)) => early = uniform(*value, scope.into()),
            Some(EarlyStreamResponseOverride::PerProtocol(protocols)) => {
                let by_protocol = STREAMING_HTTP_PROTOCOLS
                    .iter()
                    .map(|p| {
                        let resolved = match protocols.iter().find(|(k, _)| k == p) {
                            Some((_, value)) => ResolvedSettingValue {
                                value: *value,
                                source: scope.into(),
                            },
                            None => early
                                .by_protocol()
                                .iter()
                                .find(|(k, _)| k == p)
                                .map(|(_, v)| v.clone())
                                .expect("every protocol resolves"),
                        };
                        ((*p).to_owned(), resolved)
                    })
                    .collect();
                early = ResolvedEarlyStreamResponse::PerProtocol {
                    source: scope.into(),
                    by_protocol,
                };
            }
        }
    }
    ResolvedClientSettings {
        randomize_upstreams: layers.scalar(false, |l| l.randomize_upstreams),
        openai_responses_retention_seconds: layers.scalar(0, |l| l.openai_responses_retention_seconds),
        early_stream_response: early,
        stream_item_serialization: layers.scalar("auto".to_owned(), |l| l.stream_item_serialization.clone()),
        openai_responses_ping_keep_alive: layers.scalar(false, |l| l.openai_responses_ping_keep_alive),
        anthropic_messages_cache_ttl: layers.scalar("off".to_owned(), |l| l.anthropic_messages_cache_ttl.clone()),
        codex_auto_approval_models: layers.scalar(Vec::new(), |l| l.codex_auto_approval_models.clone()),
    }
}
