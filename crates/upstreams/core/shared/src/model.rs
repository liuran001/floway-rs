//! Upstream model rows. The stored JSON is a cast in TypeScript
//! (`parseStoredJson<UpstreamModel>`), so both types carry it unvalidated and
//! expose the fields the ported code reads.
//!
//! `UpstreamModel` is from `upstreams/core/shared/src/model.ts` and
//! `UpstreamModelConfig` from `model-config.ts`.

use floway_json::string::trim;
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn text<'v>(value: &'v Value, field: &str) -> &'v str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

/// One model an upstream emits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UpstreamModel(pub Value);

impl UpstreamModel {
    pub fn id(&self) -> &str {
        text(&self.0, "id")
    }

    pub fn kind(&self) -> &str {
        text(&self.0, "kind")
    }

    pub fn upstream_model_id(&self) -> &str {
        text(&self.0, "upstreamModelId")
    }
}

/// One operator-authored model row of an upstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UpstreamModelConfig(pub Value);

impl UpstreamModelConfig {
    pub fn kind(&self) -> &str {
        text(&self.0, "kind")
    }

    pub fn upstream_model_id(&self) -> &str {
        text(&self.0, "upstreamModelId")
    }

    /// `publicModelId`: the id the model is exposed under, the explicit
    /// override when set, otherwise the upstream id.
    pub fn public_model_id(&self) -> &str {
        match trim(text(&self.0, "publicModelId")) {
            "" => self.upstream_model_id(),
            configured => configured,
        }
    }
}
