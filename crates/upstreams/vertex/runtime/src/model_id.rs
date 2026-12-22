//! Port of `upstreams/vertex/shared/src/model-id.ts`.

use floway_json::string::trim;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::model_config::UpstreamModelConfig;

/// `VERTEX_ENDPOINT_KEYS`.
const ENDPOINTS: [ModelEndpoint; 4] = [
    ModelEndpoint::OpenaiChatCompletions,
    ModelEndpoint::AnthropicMessages,
    ModelEndpoint::GeminiGenerateContent,
    ModelEndpoint::Decision,
];

/// A model as the operator wrote it: `publisher/model`, the form that the
/// OpenAI-compatible endpoint takes, or bare.
/// <https://docs.cloud.google.com/vertex-ai/generative-ai/docs/migrate/openai/auth-and-credentials>
pub struct VertexModelId<'i> {
    pub publisher: Option<&'i str>,
    pub model: &'i str,
}

fn refused<T>(reason: String) -> Result<T, ValidationError> {
    Err(ValidationError(reason))
}

impl<'i> VertexModelId<'i> {
    /// `splitVertexModelId`.
    pub fn split(upstream_model_id: &'i str) -> Self {
        match upstream_model_id.split_once('/') {
            Some((publisher, model)) => Self {
                publisher: Some(publisher),
                model,
            },
            None => Self {
                publisher: None,
                model: upstream_model_id,
            },
        }
    }

    /// `assertVertexModelId`.
    fn checked(upstream_model_id: &'i str) -> Result<Self, ValidationError> {
        let id = Self::split(upstream_model_id);
        let is_blank = |part: &str| trim(part).is_empty();
        if id.publisher.is_some_and(is_blank) || is_blank(id.model) || id.model.contains('/') {
            return refused(format!(
                "Vertex model id {upstream_model_id} must be a bare model id or publisher/model"
            ));
        }
        Ok(id)
    }
}

/// `assertAnthropicPublisher`: the bare id of a Claude model.
pub fn anthropic_model(upstream_model_id: &str) -> Result<&str, ValidationError> {
    let VertexModelId { publisher, model } = VertexModelId::checked(upstream_model_id)?;
    match publisher {
        Some(publisher) if publisher != "anthropic" => refused(format!(
            "Vertex model {upstream_model_id} is published by {publisher}, not anthropic, so it has no Anthropic \
             Messages surface"
        )),
        _ => Ok(model),
    }
}

fn names(endpoints: impl IntoIterator<Item = ModelEndpoint>) -> String {
    let names: Vec<_> = endpoints.into_iter().map(ModelEndpoint::as_str).collect();
    names.join(", ")
}

/// `assertVertexManualModel`.
pub fn check_manual_model(model: &UpstreamModelConfig) -> Result<(), ValidationError> {
    let (id, endpoints) = (&model.upstream_model_id, model.endpoints);
    let publisher = VertexModelId::checked(id)?.publisher;
    let unsupported = names(endpoints.iter().filter(|endpoint| !ENDPOINTS.contains(endpoint)));
    if !unsupported.is_empty() {
        return refused(format!(
            "model {id} declares {unsupported}; Vertex AI serves only {}",
            names(ENDPOINTS)
        ));
    }
    match model.kind {
        ModelKind::Decision if endpoints != ModelEndpoints::of(&[ModelEndpoint::Decision]) => {
            refused(format!("decision model {id} must declare the decision endpoint alone"))
        }
        // Decisions name their model in the body, where a publisher means
        // nothing.
        ModelKind::Decision if publisher.is_some() => refused(format!("decision model {id} must be a bare model id")),
        ModelKind::Decision => Ok(()),
        ModelKind::Generation if endpoints.has(ModelEndpoint::Decision) => refused(format!(
            "generation model {id} declares decision; only a decision model declares the decision endpoint"
        )),
        ModelKind::Generation if endpoints.has(ModelEndpoint::AnthropicMessages) => anthropic_model(id).map(|_| ()),
        ModelKind::Generation => Ok(()),
        kind => refused(format!(
            "model {id} has kind {}; Vertex AI serves only generation and decision models",
            kind.as_str()
        )),
    }
}
