//! Google AI Studio: the Gemini API by an API key. Of this server only; the
//! TypeScript Floway reaches it through a custom upstream.
//!
//! Conversations and pictures go to GenerateContent, embeddings and decisions
//! to the methods of their own, and the models come from Google's listing with
//! what Google's documentation says of them ([`known`]).
//! <https://ai.google.dev/api>

mod known;
mod models;
mod pipelines;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_json::string::trim;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field, non_empty_string_field};
use floway_upstream_shared::options::{ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::{Value, json};

pub const KIND: &str = "aistudio";

/// As for Vertex AI, which has the same models.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        // The OpenAI-compatible endpoint has no tools of `type: "custom"`.
        openai_chat_completions_custom_tools: Support::Shim,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_web_search: Support::Shim,
        openai_responses_image_generation: Support::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_custom_tools: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        anthropic_messages_web_search: Support::Shim,
        anthropic_messages_strip_billing_attribution: true,
        ..UpstreamOptionValues::default()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AiStudioUpstreamConfig {
    pub api_key: String,
    /// Whether the models Google lists are offered beside the operator's.
    pub lists_models: bool,
}

impl AiStudioUpstreamConfig {
    /// The configuration as it is stored.
    pub fn to_config(&self) -> Value {
        json!({ "apiKey": self.api_key, "modelsFetch": { "enabled": self.lists_models } })
    }
}

fn malformed<T>(reason: impl std::fmt::Display) -> Result<T, ValidationError> {
    Err(ValidationError(format!("Malformed aistudio upstream config: {reason}")))
}

pub fn parse_aistudio_upstream_config(config: &Value) -> Result<AiStudioUpstreamConfig, ValidationError> {
    let Some(config) = config.as_object() else {
        return malformed("config must be an object");
    };
    let api_key = non_empty_string_field(config.get("apiKey"), "aistudio upstream config: apiKey")?;
    let lists_models = match config.get("modelsFetch") {
        None | Some(Value::Null) => true,
        Some(fetch) => match fetch.get("enabled") {
            Some(Value::Bool(enabled)) => *enabled,
            _ => return malformed("modelsFetch.enabled must be a boolean"),
        },
    };
    Ok(AiStudioUpstreamConfig {
        api_key: trim(&api_key).to_owned(),
        lists_models,
    })
}

/// The configuration of a record of this kind.
pub fn aistudio_config(record: &UpstreamRecord) -> Result<AiStudioUpstreamConfig, ValidationError> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected aistudio upstream record, got {}",
            record.kind
        )));
    }
    parse_aistudio_upstream_config(&record.config)
}

const GENERATION: ModelEndpoints = ModelEndpoints::of(&[
    ModelEndpoint::GeminiGenerateContent,
    ModelEndpoint::OpenaiChatCompletions,
]);
const EMBEDDING: ModelEndpoints = ModelEndpoints::of(&[ModelEndpoint::OpenaiEmbeddings]);
const DECISION: ModelEndpoints = ModelEndpoints::of(&[ModelEndpoint::Decision]);

pub fn validate_aistudio_manual_models(value: Option<&Value>) -> Result<Vec<UpstreamModelConfig>, ValidationError> {
    let models = models_field(value, KIND)?;
    for model in &models {
        let id = &model.upstream_model_id;
        if trim(id.strip_prefix("models/").unwrap_or(id)).is_empty() {
            return malformed(format_args!("{id} is not a model id"));
        }
        let served = match model.kind {
            ModelKind::Generation => GENERATION,
            ModelKind::Embedding => EMBEDDING,
            ModelKind::Decision => DECISION,
            kind => {
                let kind = kind.as_str();
                return malformed(format_args!(
                    "model {id} has kind {kind}; AI Studio serves only generation, embedding and decision models"
                ));
            }
        };
        if let Some(other) = model.endpoints.iter().find(|endpoint| !served.has(*endpoint)) {
            let (other, kind) = (other.as_str(), model.kind.as_str());
            return malformed(format_args!(
                "{kind} model {id} declares {other}, which AI Studio does not have for it"
            ));
        }
        if model.decision_target.is_some() {
            return malformed("decision target is not configurable on this upstream");
        }
    }
    Ok(models)
}

/// Only an upstream that takes Google's listing can do without any model of the
/// operator's.
pub fn check_has_models(config: &Value, manual_models: &[UpstreamModelConfig]) -> Result<(), ValidationError> {
    if manual_models.is_empty() && !parse_aistudio_upstream_config(config)?.lists_models {
        return malformed("models must be a non-empty array");
    }
    Ok(())
}

pub struct AiStudioUpstream {
    pipelines: UpstreamPipelines,
}

impl Default for AiStudioUpstream {
    fn default() -> Self {
        Self {
            pipelines: pipelines::aistudio_pipelines(),
        }
    }
}

impl Upstream for AiStudioUpstream {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn default_options(&self) -> UpstreamOptionValues {
        default_options()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode {
        UpstreamCatalogMode::Hybrid
    }

    fn pipelines(&self) -> &UpstreamPipelines {
        &self.pipelines
    }

    fn requires_network_for_models(&self, config: &Value) -> Result<bool> {
        Ok(config["modelsFetch"]["enabled"] != Value::Bool(false))
    }

    fn same_remote_connection(&self, previous: &UpstreamRecord, next: &UpstreamRecord) -> Result<bool> {
        let (previous, next) = (aistudio_config(previous)?, aistudio_config(next)?);
        Ok(previous.lists_models && previous == next)
    }

    fn get_models<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        manual_models: &'c [UpstreamModelConfig],
        access: UpstreamAccess,
    ) -> BoxFuture<'c, Result<Vec<UpstreamModel>>> {
        Box::pin(async move { models::get_models(record, manual_models, &*access.fetcher).await })
    }

    fn project_manual_models(
        &self,
        record: &UpstreamRecord,
        manual_models: &[UpstreamModelConfig],
    ) -> Result<Vec<UpstreamModel>> {
        models::project_manual_models(record, manual_models)
    }
}
