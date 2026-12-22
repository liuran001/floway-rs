//! Per-upstream model name prefix. Port of
//! `upstreams/core/shared/src/model-prefix.ts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ValidationError;

/// The two forms a prefixed upstream's models are addressed or listed in.
/// Declaration order is the canonical order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AddressableForm {
    Unprefixed,
    Prefixed,
}

impl AddressableForm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unprefixed => "unprefixed",
            Self::Prefixed => "prefixed",
        }
    }
}

const FORM_ORDER: [AddressableForm; 2] = [AddressableForm::Unprefixed, AddressableForm::Prefixed];

/// `addressable` is what the data plane accepts; `listed`, always a subset, is
/// what `/v1/models` surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPrefixConfig {
    pub prefix: String,
    pub addressable: Vec<AddressableForm>,
    pub listed: Vec<AddressableForm>,
}

/// Caps the operator-controlled prefix: the data plane tests it against every
/// inbound model id.
pub const MODEL_PREFIX_MAX_LENGTH: usize = 64;

/// `MODEL_PREFIX_REGEX`, `/^[a-zA-Z0-9._-]+(\/[a-zA-Z0-9._-]+)*\/$/`:
/// non-empty segments, each followed by exactly one slash.
pub fn is_model_prefix(prefix: &str) -> bool {
    prefix.strip_suffix('/').is_some_and(|body| {
        body.split('/').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
    })
}

// Unknown members are an error rather than dropped: `["foo"]` would otherwise
// surface as an empty list and hide the real fault.
fn parse_forms(input: Option<&Value>, field: &str) -> Result<Vec<AddressableForm>, ValidationError> {
    input
        .and_then(Value::as_array)
        .ok_or_else(|| ValidationError::new(format!("modelPrefix.{field} must be an array")))?
        .iter()
        .map(|item| {
            FORM_ORDER
                .into_iter()
                .find(|form| item.as_str() == Some(form.as_str()))
                .ok_or_else(|| {
                    ValidationError::new(format!(
                        "modelPrefix.{field} entry must be 'unprefixed' or 'prefixed', got {item}"
                    ))
                })
        })
        .collect()
}

fn canonical_forms(forms: &[AddressableForm]) -> Vec<AddressableForm> {
    FORM_ORDER.into_iter().filter(|form| forms.contains(form)).collect()
}

fn check_prefix(prefix: Option<&str>) -> Result<&str, ValidationError> {
    let prefix = prefix
        .filter(|prefix| is_model_prefix(prefix))
        .ok_or_else(|| ValidationError::new("modelPrefix.prefix is invalid"))?;
    if prefix.len() > MODEL_PREFIX_MAX_LENGTH {
        return Err(ValidationError::new(format!(
            "modelPrefix.prefix must be at most {MODEL_PREFIX_MAX_LENGTH} characters"
        )));
    }
    Ok(prefix)
}

impl ModelPrefixConfig {
    /// `normalizeModelPrefix` on parts whose types are already known.
    pub fn normalized(
        prefix: &str,
        addressable: &[AddressableForm],
        listed: &[AddressableForm],
    ) -> Result<Self, ValidationError> {
        let prefix = check_prefix(Some(prefix))?.to_owned();
        let addressable = canonical_forms(addressable);
        let listed = canonical_forms(listed);
        if addressable.is_empty() {
            return Err(ValidationError::new("modelPrefix.addressable must be non-empty"));
        }
        if let Some(form) = listed.iter().find(|form| !addressable.contains(form)) {
            return Err(ValidationError::new(format!(
                "modelPrefix.listed entry '{}' is not in modelPrefix.addressable",
                form.as_str()
            )));
        }
        Ok(Self {
            prefix,
            addressable,
            listed,
        })
    }
}

/// `normalizeModelPrefix` on unchecked JSON; `null` means no prefix policy.
pub fn normalize_model_prefix(input: &Value) -> Result<Option<ModelPrefixConfig>, ValidationError> {
    if input.is_null() {
        return Ok(None);
    }
    if !input.is_object() && !input.is_array() {
        return Err(ValidationError::new("modelPrefix must be an object or null"));
    }
    let prefix = check_prefix(input.get("prefix").and_then(Value::as_str))?;
    let addressable = parse_forms(input.get("addressable"), "addressable")?;
    let listed = parse_forms(input.get("listed"), "listed")?;
    ModelPrefixConfig::normalized(prefix, &addressable, &listed).map(Some)
}
