//! The catalog of operator-configurable upstream behavior options and their
//! validation. Port of `upstreams/core/shared/src/options.ts`. Defaults belong
//! to each upstream package, not here.

use floway_json::string::{compare_code_units, length, trim};
use serde::{Deserialize, Serialize};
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
    ("instructionRole", Enum(&["preserve", "system", "developer"])),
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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UpstreamOptionOverrides(pub Map<String, Value>);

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
