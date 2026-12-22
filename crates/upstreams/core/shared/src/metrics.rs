//! Upstream metric identities. Port of
//! `upstreams/core/shared/src/metrics/identity.ts`.

use floway_json::string::compare_code_units;
use floway_json::{js_number, normalize_js_key_order, read_finite};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::ValidationError;

/// A metric series: a name and flat JSON labels in canonical key order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamMetricIdentity {
    pub name: String,
    pub labels: Map<String, Value>,
}

/// `normalizeUpstreamMetricIdentity`.
pub fn normalize_upstream_metric_identity(
    name: &str,
    labels: &Value,
) -> Result<UpstreamMetricIdentity, ValidationError> {
    if name.is_empty() {
        return Err(ValidationError::new("Upstream metric name must be a nonempty string"));
    }
    let labels = labels
        .as_object()
        .ok_or_else(|| ValidationError::new("Upstream metric labels must be an object"))?;
    let mut entries: Vec<_> = labels.iter().collect();
    entries.sort_by(|(left, _), (right, _)| compare_code_units(left, right));
    let entries = entries
        .into_iter()
        .map(|(key, value)| {
            if key.is_empty() {
                return Err(ValidationError::new(
                    "Upstream metric label names must be nonempty strings",
                ));
            }
            let value = match value {
                Value::Number(_) => js_number(
                    read_finite(value)
                        .ok_or_else(|| ValidationError::new("Upstream metric number labels must be finite"))?,
                ),
                Value::Array(_) | Value::Object(_) => {
                    return Err(ValidationError::new("Upstream metric labels must be flat JSON values"));
                }
                Value::Null | Value::Bool(_) | Value::String(_) => value.clone(),
            };
            Ok((key.clone(), value))
        })
        .collect::<Result<Map<_, _>, _>>()?;
    // `Object.fromEntries` enumerates array-index keys first whatever order
    // they were added in.
    let mut labels = Value::Object(entries);
    normalize_js_key_order(&mut labels);
    let Value::Object(labels) = labels else {
        unreachable!("labels stay an object")
    };
    Ok(UpstreamMetricIdentity {
        name: name.to_owned(),
        labels,
    })
}
