//! Model metadata: what a model can do, what it costs and how its upstream is
//! told apart. Port of `upstreams/core/shared/src/model.ts`.

use floway_pricing::ModelPricing;
use floway_protocols::decision::DecisionProtocol;
use floway_protocols::rerank::RerankProtocol;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::endpoints::{ModelEndpoints, ModelKind};
use crate::js_number;
use crate::options::{UpstreamOptionOverrides, UpstreamOptionValues};

/// The wire protocol of a rerank model and the path that replaces the
/// protocol's own. Stated on each model, since rerank has no neutral URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankTarget {
    #[serde(with = "rerank_protocol")]
    pub protocol: RerankProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// As `RerankTarget`, for decision models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionTarget {
    #[serde(with = "decision_protocol")]
    pub protocol: DecisionProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

macro_rules! by_name {
    ($module:ident, $type:ty) => {
        mod $module {
            use serde::de::Error;
            use serde::{Deserialize, Deserializer, Serializer};

            pub fn serialize<S: Serializer>(value: &$type, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(value.as_str())
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<$type, D::Error> {
                let name = String::deserialize(deserializer)?;
                <$type>::from_name(&name).ok_or_else(|| D::Error::custom(format!("unsupported protocol {name}")))
            }
        }
    };
}
by_name!(rerank_protocol, floway_protocols::rerank::RerankProtocol);
by_name!(decision_protocol, floway_protocols::decision::DecisionProtocol);

/// What a model reads or writes. Only `Text` and `Image` are ever written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    Text,
    Image,
    Audio,
}

impl Modality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
        }
    }
}

const INPUT_MODALITY_ORDER: [Modality; 3] = [Modality::Text, Modality::Image, Modality::Audio];
pub const OUTPUT_MODALITY_ORDER: [Modality; 2] = [Modality::Text, Modality::Image];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modalities {
    pub input: Vec<Modality>,
    pub output: Vec<Modality>,
}

/// Named effort levels without `none`: turning reasoning off is `can_disable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningEffort {
    pub supported: Vec<String>,
    pub default: String,
}

/// A caller-supplied token budget; an absent bound is an unknown one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct BudgetTokens {
    #[serde(with = "js_number", default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(with = "js_number", default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reasoning {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<BudgetTokens>,
    /// The model decides how much reasoning to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_disable: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerationModelInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modalities: Option<Modalities>,
    /// Whether the upstream accepts the image detail `original`; a client that
    /// reads `true` here sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_detail_original: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

impl GenerationModelInfo {
    pub fn is_empty(&self) -> bool {
        self.modalities.is_none() && self.image_detail_original.is_none() && self.reasoning.is_none()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelLimits {
    #[serde(with = "js_number", default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<f64>,
    #[serde(with = "js_number", default, skip_serializing_if = "Option::is_none")]
    pub max_context_window_tokens: Option<f64>,
    #[serde(with = "js_number", default, skip_serializing_if = "Option::is_none")]
    pub max_prompt_tokens: Option<f64>,
}

/// Which models may replay an opaque blob this one emitted. Without a key the
/// upstream's model id stands in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpaqueBlobCompatibilityScope {
    pub bind_to_upstream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpaqueBlobCompatibilityIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_id: Option<String>,
    pub key: String,
}

impl OpaqueBlobCompatibilityScope {
    /// `materializeOpaqueBlobCompatibilityIdentity`.
    pub fn identity(&self, upstream_id: &str, upstream_model_id: &str) -> OpaqueBlobCompatibilityIdentity {
        OpaqueBlobCompatibilityIdentity {
            upstream_id: self.bind_to_upstream.then(|| upstream_id.to_owned()),
            key: self.key.clone().unwrap_or_else(|| upstream_model_id.to_owned()),
        }
    }
}

/// One model an upstream emits: `UpstreamModel`, with the fields of
/// `ModelMetadata` first. `kind` follows from the endpoints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamModel {
    pub id: String,
    #[serde(rename = "display_name", default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(rename = "owned_by", default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    #[serde(with = "js_number", default, skip_serializing_if = "Option::is_none")]
    pub created: Option<f64>,
    #[serde(default)]
    pub limits: ModelLimits,
    pub kind: ModelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationModelInfo>,
    #[serde(default)]
    pub endpoints: ModelEndpoints,
    /// The upstream's own catalog id. A variant the upstream selects per
    /// request is told by `upstream_data` instead.
    pub upstream_model_id: String,
    #[serde(default)]
    pub opaque_blob_compatibility_scope: OpaqueBlobCompatibilityScope,
    /// What the upstream needs to call the model, in a shape of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank_target: Option<RerankTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_target: Option<DecisionTarget>,
    /// The effective options, every layer applied.
    #[serde(default)]
    pub options: UpstreamOptionValues,
    /// What the upstream itself pins on this model, for the dashboard; absent
    /// when it pins nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_overrides: Option<UpstreamOptionOverrides>,
}

/// A model reached a pipeline its catalog row does not equip it for.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Model {model_id} has no {what} target")]
pub struct MissingTargetError {
    pub model_id: String,
    pub what: &'static str,
}

impl UpstreamModel {
    /// A model of which a listing states no more than its id.
    pub fn listed(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            display_name: None,
            owned_by: None,
            created: None,
            limits: ModelLimits::default(),
            kind: ModelKind::Generation,
            pricing: None,
            generation: None,
            endpoints: ModelEndpoints::NONE,
            upstream_model_id: id.to_owned(),
            opaque_blob_compatibility_scope: OpaqueBlobCompatibilityScope {
                bind_to_upstream: true,
                key: None,
            },
            upstream_data: Some(Value::from(id)),
            rerank_target: None,
            decision_target: None,
            options: UpstreamOptionValues::default(),
            option_overrides: None,
        }
    }

    fn missing(&self, what: &'static str) -> MissingTargetError {
        MissingTargetError {
            model_id: self.id.clone(),
            what,
        }
    }

    pub fn require_decision_target(&self) -> Result<&DecisionTarget, MissingTargetError> {
        self.decision_target.as_ref().ok_or_else(|| self.missing("decision"))
    }

    pub fn require_rerank_target(&self) -> Result<&RerankTarget, MissingTargetError> {
        self.rerank_target.as_ref().ok_or_else(|| self.missing("rerank"))
    }

    pub fn output_modalities(&self) -> Vec<Modality> {
        effective_output_modalities(self.kind, self.endpoints, self.generation.as_ref())
    }

    pub fn supports_text_output(&self) -> bool {
        self.output_modalities().contains(&Modality::Text)
    }

    pub fn supports_image_output(&self) -> bool {
        self.output_modalities().contains(&Modality::Image)
    }

    pub fn supports_text_chat(&self) -> bool {
        supports_text_chat(self.kind, self.endpoints, self.generation.as_ref())
    }
}

/// `modelSupportsTextChat`: conversation takes a chat endpoint and text
/// output. Image-only Gemini models have the first without the second.
pub fn supports_text_chat(
    kind: ModelKind,
    endpoints: ModelEndpoints,
    generation: Option<&GenerationModelInfo>,
) -> bool {
    endpoints.has_chat() && effective_output_modalities(kind, endpoints, generation).contains(&Modality::Text)
}

pub fn effective_output_modalities(
    kind: ModelKind,
    endpoints: ModelEndpoints,
    generation: Option<&GenerationModelInfo>,
) -> Vec<Modality> {
    if kind != ModelKind::Generation {
        return Vec::new();
    }
    match generation.and_then(|generation| generation.modalities.as_ref()) {
        Some(modalities) => modalities.output.clone(),
        None => default_output_modalities(endpoints).to_vec(),
    }
}

/// `defaultOutputModalitiesForEndpoints`.
pub fn default_output_modalities(endpoints: ModelEndpoints) -> &'static [Modality] {
    match (endpoints.has_text_generation(), endpoints.has_image()) {
        (true, true) => &OUTPUT_MODALITY_ORDER,
        (false, true) => &[Modality::Image],
        _ => &[Modality::Text],
    }
}

/// OpenAI's image endpoints always answer with images and never with text.
fn requires_image(endpoints: ModelEndpoints) -> bool {
    endpoints.has_image()
}

fn forbids_text(endpoints: ModelEndpoints) -> bool {
    endpoints.has_image() && !endpoints.has_text_generation()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputModalityViolation {
    MissingImageOutput,
    UnexpectedTextOutput,
}

pub fn validate_output_modalities(
    endpoints: ModelEndpoints,
    output: &[Modality],
) -> Result<(), OutputModalityViolation> {
    if requires_image(endpoints) && !output.contains(&Modality::Image) {
        return Err(OutputModalityViolation::MissingImageOutput);
    }
    if forbids_text(endpoints) && output.contains(&Modality::Text) {
        return Err(OutputModalityViolation::UnexpectedTextOutput);
    }
    Ok(())
}

/// `reconcileGenerationForEndpoints`: the modalities as the endpoints allow
/// them, dropped when they say no more than the default.
pub fn reconcile_generation(
    generation: Option<GenerationModelInfo>,
    endpoints: ModelEndpoints,
) -> Option<GenerationModelInfo> {
    let mut generation = generation?;
    let Some(modalities) = generation.modalities.take() else {
        return Some(generation);
    };
    let default = default_output_modalities(endpoints);
    let output = OUTPUT_MODALITY_ORDER.into_iter().filter(|modality| match modality {
        Modality::Image if requires_image(endpoints) => true,
        Modality::Text if forbids_text(endpoints) => false,
        modality => modalities.output.contains(modality),
    });
    let mut output: Vec<_> = output.collect();
    if output.is_empty() {
        output = default.to_vec();
    }
    let input = INPUT_MODALITY_ORDER
        .into_iter()
        .filter(|m| modalities.input.contains(m));
    let input: Vec<_> = input.collect();
    if input != [Modality::Text] || output != default {
        generation.modalities = Some(Modalities { input, output });
    }
    (!generation.is_empty()).then_some(generation)
}
