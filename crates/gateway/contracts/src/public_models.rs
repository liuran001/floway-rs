//! `GET /v1/models`, for clients of OpenAI and of Anthropic at once. Port of
//! `gateway/contracts/src/public-models.ts`.

use floway_pricing::ModelPricing;
use floway_upstream_shared::endpoints::{ModelEndpoints, ModelKind};
use floway_upstream_shared::js_number;
use floway_upstream_shared::model::{GenerationModelInfo, ModelLimits, OpaqueBlobCompatibilityScope};
use serde::Serialize;
use serde_json::Value;

use crate::aliases::AliasSelection;

/// The alias an entry was made from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AliasedFrom {
    pub selection: AliasSelection,
    /// `AliasTarget[]`, as stored.
    pub targets: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PublicModel {
    pub id: String,
    pub object: &'static str,
    #[serde(rename = "type")]
    pub kind_of_object: &'static str,
    pub display_name: String,
    pub limits: ModelLimits,
    pub kind: ModelKind,
    /// What the upstreams serve natively. Translation makes more of it
    /// callable.
    pub endpoints: ModelEndpoints,
    #[serde(rename = "opaqueBlobCompatibilityScope")]
    pub opaque_blob_compatibility_scope: OpaqueBlobCompatibilityScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    #[serde(with = "js_number", skip_serializing_if = "Option::is_none")]
    pub created: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationModelInfo>,
    #[serde(rename = "aliasedFrom", skip_serializing_if = "Option::is_none")]
    pub aliased_from: Option<AliasedFrom>,
    /// The id is accepted but not listed. Only the dashboard asks for such.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unlisted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PublicModelsResponse {
    pub object: &'static str,
    pub has_more: bool,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
    pub data: Vec<PublicModel>,
}

impl PublicModelsResponse {
    pub fn new(data: Vec<PublicModel>) -> Self {
        Self {
            object: "list",
            has_more: false,
            first_id: data.first().map(|model| model.id.clone()),
            last_id: data.last().map(|model| model.id.clone()),
            data,
        }
    }
}
