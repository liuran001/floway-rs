//! The catalog of operator-configurable upstream behavior options and their
//! validation. Port of `upstreams/core/shared/src/options.ts`. Defaults belong
//! to each upstream package, not here.

use floway_json::string::{compare_code_units, length, trim};
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::error::ValidationError;

/// `UpstreamOptionSpec`, restricted to the kinds the catalog uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamOptionSpec {
    Boolean,
    Enum(&'static [&'static str]),
    /// `{ preset }` or `{ value }`, the value holding at least `min_length`
    /// UTF-16 units once trimmed.
    PresetOrString {
        presets: &'static [&'static str],
        min_length: usize,
    },
}

use UpstreamOptionSpec::{Boolean, Enum, PresetOrString};

const NATIVE_OR_SHIM: UpstreamOptionSpec = Enum(&["native", "shim"]);

/// `UPSTREAM_OPTION_SPECS`, in declaration order.
pub const UPSTREAM_OPTION_SPECS: [(&str, UpstreamOptionSpec); 21] = [
    ("vendorDialect", Enum(&["standard", "deepseek", "qwen", "mistral"])),
    ("usageCachedTokensAccounting", Enum(&["auto", "exclusive"])),
    ("stripPromptCacheKey", Boolean),
    ("instructionRole", Enum(&["preserve", "system", "developer", "user"])),
    ("inlineSystem", Enum(&["keep", "rewrite-disallowed", "rewrite-all"])),
    ("emptyToolsToolChoiceNone", Boolean),
    ("openaiChatCompletionsCustomTools", NATIVE_OR_SHIM),
    ("openaiResponsesCompaction", Enum(&["native", "native-decrypt", "shim"])),
    ("openaiResponsesWebSearch", NATIVE_OR_SHIM),
    ("openaiResponsesImageGeneration", NATIVE_OR_SHIM),
    ("openaiResponsesCollaboration", NATIVE_OR_SHIM),
    ("openaiResponsesCustomTools", NATIVE_OR_SHIM),
    ("openaiResponsesAgentMessages", NATIVE_OR_SHIM),
    ("openaiResponsesStandaloneToolOutput", NATIVE_OR_SHIM),
    ("openaiResponsesNullUnresolvedFunctionCallNamespace", Boolean),
    ("openaiResponsesStore", Enum(&["preserve", "force-false"])),
    (
        "openaiResponsesPersistentEffort",
        PresetOrString {
            presets: &["off", "default", "highest"],
            min_length: 1,
        },
    ),
    ("anthropicMessagesWebSearch", NATIVE_OR_SHIM),
    ("anthropicMessagesStripBillingAttribution", Boolean),
    ("geminiGenerateContentWebSearch", NATIVE_OR_SHIM),
    ("geminiGenerateContentUrlContext", NATIVE_OR_SHIM),
];

/// `UPSTREAM_OPTION_SPECS[id]`, or `None` for an unknown id.
pub fn upstream_option_spec(id: &str) -> Option<UpstreamOptionSpec> {
    UPSTREAM_OPTION_SPECS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, spec)| *spec)
}

/// `UpstreamOptionOverrides`: a sparse layer. An absent key inherits; a
/// present key pins the option, even to the inherited value.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(transparent)]
pub struct UpstreamOptionOverrides(pub Map<String, Value>);

/// Reads a stored layer: an id of another version stays and says nothing, an
/// option this version knows must hold one of its values.
impl<'de> Deserialize<'de> for UpstreamOptionOverrides {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Map::deserialize(deserializer)?;
        for (id, value) in &entries {
            let reason = upstream_option_spec(id).and_then(|spec| describe_option_value_error(spec, value));
            if let Some(reason) = reason {
                return Err(D::Error::custom(format!("{id} {reason}")));
            }
        }
        Ok(Self(entries))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VendorDialect {
    #[default]
    Standard,
    Deepseek,
    Qwen,
    Mistral,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CachedTokensAccounting {
    #[default]
    Auto,
    Exclusive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstructionRole {
    #[default]
    Preserve,
    System,
    Developer,
    User,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InlineSystem {
    #[default]
    Keep,
    RewriteDisallowed,
    RewriteAll,
}

/// Whether the upstream does it itself or Floway stands in for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Support {
    #[default]
    Native,
    Shim,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResponsesCompaction {
    #[default]
    Native,
    NativeDecrypt,
    Shim,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResponsesStore {
    #[default]
    Preserve,
    ForceFalse,
}

/// `{ preset }` or `{ value }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PersistentEffort {
    Preset(EffortPreset),
    Value(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EffortPreset {
    Off,
    Default,
    Highest,
}

impl Default for PersistentEffort {
    fn default() -> Self {
        Self::Preset(EffortPreset::Off)
    }
}

/// `UpstreamOptionValues`: every option with its value, in the order the JSON
/// has. An option missing from a stored row leaves the traffic alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UpstreamOptionValues {
    pub anthropic_messages_strip_billing_attribution: bool,
    pub anthropic_messages_web_search: Support,
    pub empty_tools_tool_choice_none: bool,
    pub gemini_generate_content_url_context: Support,
    pub gemini_generate_content_web_search: Support,
    pub inline_system: InlineSystem,
    pub instruction_role: InstructionRole,
    pub openai_chat_completions_custom_tools: Support,
    pub openai_responses_agent_messages: Support,
    pub openai_responses_collaboration: Support,
    pub openai_responses_compaction: ResponsesCompaction,
    pub openai_responses_custom_tools: Support,
    pub openai_responses_image_generation: Support,
    pub openai_responses_null_unresolved_function_call_namespace: bool,
    pub openai_responses_persistent_effort: PersistentEffort,
    pub openai_responses_standalone_tool_output: Support,
    pub openai_responses_store: ResponsesStore,
    pub openai_responses_web_search: Support,
    pub strip_prompt_cache_key: bool,
    pub usage_cached_tokens_accounting: CachedTokensAccounting,
    pub vendor_dialect: VendorDialect,
}

impl UpstreamOptionValues {
    /// `resolveEffectiveOptions`, `self` being the upstream's defaults. The
    /// order is the operator's layer for the upstream, then the layer of the
    /// model, so a technical necessity of a model outlives an operator's
    /// upstream-wide choice.
    pub fn resolve<'l>(
        &self,
        layers: impl IntoIterator<Item = Option<&'l UpstreamOptionOverrides>>,
    ) -> Result<Self, ValidationError> {
        let mut values = serde_json::to_value(self).expect("options serialize");
        let resolved = values.as_object_mut().expect("options are an object");
        for (id, value) in layers.into_iter().flatten().flat_map(|layer| &layer.0) {
            if resolved.contains_key(id) {
                resolved.insert(id.clone(), value.clone());
            }
        }
        serde_json::from_value(values).map_err(|error| ValidationError(format!("Invalid upstream options: {error}")))
    }
}

/// `describeOptionValueError`: why `value` violates `spec`, if it does.
pub fn describe_option_value_error(spec: UpstreamOptionSpec, value: &Value) -> Option<String> {
    let is_one_of = |value: &Value, allowed: &[&str]| value.as_str().is_some_and(|text| allowed.contains(&text));
    match spec {
        Boolean => (!value.is_boolean()).then(|| "must be a boolean".to_owned()),
        Enum(values) => (!is_one_of(value, values)).then(|| format!("must be one of {}", values.join(", "))),
        PresetOrString { presets, min_length } => {
            let mut entries = value.as_object().into_iter().flatten();
            match (entries.next(), entries.next()) {
                (Some((key, preset)), None) if key == "preset" => {
                    (!is_one_of(preset, presets)).then(|| format!("preset must be one of {}", presets.join(", ")))
                }
                (Some((key, value)), None) if key == "value" => match value.as_str() {
                    None => Some("value must be a string".to_owned()),
                    Some(text) => (length(trim(text)) < min_length)
                        .then(|| format!("value must be at least {min_length} characters")),
                },
                _ => Some(format!(
                    "must be {{ preset: {} }} or {{ value: string }}",
                    presets.join(" | ")
                )),
            }
        }
    }
}

/// Why an option-override map is rejected. Each caller words it for its field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionOverridesError {
    NotObject,
    InvalidValue { id: String, reason: String },
    UnknownIds(Vec<String>),
}

/// `validateOptionOverridesRecord`: the shared validator of every untrusted
/// override map. The result has sorted keys, so equal maps serialize alike.
pub fn validate_option_overrides_record(value: &Value) -> Result<UpstreamOptionOverrides, OptionOverridesError> {
    let entries = value.as_object().ok_or(OptionOverridesError::NotObject)?;
    let mut known = Vec::new();
    let mut unknown = Vec::new();
    for (id, entry) in entries {
        let Some(spec) = upstream_option_spec(id) else {
            unknown.push(id.clone());
            continue;
        };
        if let Some(reason) = describe_option_value_error(spec, entry) {
            return Err(OptionOverridesError::InvalidValue { id: id.clone(), reason });
        }
        known.push((id.clone(), entry.clone()));
    }
    if !unknown.is_empty() {
        return Err(OptionOverridesError::UnknownIds(unknown));
    }
    known.sort_by(|(left, _), (right, _)| compare_code_units(left, right));
    Ok(UpstreamOptionOverrides(known.into_iter().collect()))
}

/// `parseOptionOverridesWire`.
pub fn parse_option_overrides_wire(value: &Value) -> Result<UpstreamOptionOverrides, ValidationError> {
    validate_option_overrides_record(value).map_err(|error| {
        ValidationError(match error {
            OptionOverridesError::NotObject => "option_overrides must be an object".to_owned(),
            OptionOverridesError::InvalidValue { id, reason } => format!("option_overrides.{id} {reason}"),
            OptionOverridesError::UnknownIds(ids) => format!("Unknown option_overrides ids: {}", ids.join(", ")),
        })
    })
}

/// `normalizeOptionOverrides`.
pub fn normalize_option_overrides(value: &Value) -> Result<UpstreamOptionOverrides, ValidationError> {
    validate_option_overrides_record(value).map_err(|error| {
        ValidationError(match error {
            OptionOverridesError::NotObject => "optionOverrides must be an object".to_owned(),
            OptionOverridesError::InvalidValue { id, reason } => format!("optionOverrides[\"{id}\"] {reason}"),
            OptionOverridesError::UnknownIds(ids) => format!("Unknown optionOverrides ids: {}", ids.join(", ")),
        })
    })
}
