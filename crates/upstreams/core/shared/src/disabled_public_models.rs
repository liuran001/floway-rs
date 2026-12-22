//! Port of `upstreams/core/shared/src/disabled-public-models.ts`.

use std::collections::HashSet;

use floway_json::string::trim;
use serde_json::Value;

use crate::error::{ValidationError, js_typeof};

/// `normalizeDisabledPublicModelIds` on ids already known to be strings:
/// trimmed, deduplicated, in first-seen order, without empty ids.
pub fn normalize_disabled_public_model_ids<S: AsRef<str>>(ids: &[S]) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.iter()
        .map(|raw| trim(raw.as_ref()))
        .filter(|id| !id.is_empty() && seen.insert(*id))
        .map(str::to_owned)
        .collect()
}

/// `normalizeDisabledPublicModelIds` on decoded JSON, whose element types are
/// unchecked.
pub fn normalize_disabled_public_model_ids_json(ids: &[Value]) -> Result<Vec<String>, ValidationError> {
    let ids = ids
        .iter()
        .map(|raw| {
            raw.as_str().ok_or_else(|| {
                ValidationError::new(format!(
                    "disabledPublicModelIds entries must be strings, got {}",
                    js_typeof(raw)
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(normalize_disabled_public_model_ids(&ids))
}

/// `parseDisabledPublicModelIdsWire`: the import path's parser. An absent
/// field means nothing is disabled (older exports predate the column).
pub fn parse_disabled_public_model_ids_wire(value: Option<&Value>) -> Result<Vec<String>, ValidationError> {
    let Some(value) = value else { return Ok(Vec::new()) };
    let entries = value
        .as_array()
        .ok_or_else(|| ValidationError::new("disabled_public_model_ids must be an array of strings"))?;
    if !entries.iter().all(Value::is_string) {
        return Err(ValidationError::new(
            "disabled_public_model_ids entries must be strings",
        ));
    }
    normalize_disabled_public_model_ids_json(entries)
}
