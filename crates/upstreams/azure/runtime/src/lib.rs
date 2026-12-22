//! Port of Floway's `upstreams/azure/runtime`: Azure OpenAI and Azure AI
//! Foundry. The operator states every model; there is no listing to ask.

mod endpoint;
mod pipelines;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_protocols::decision::DecisionProtocol;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model::{DecisionTarget, OpaqueBlobCompatibilityScope, UpstreamModel};
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field, non_empty_string_field};
use floway_upstream_shared::options::{ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::{Value, json};

pub const KIND: &str = "azure";

/// `AZURE_DEFAULT_OPTIONS`.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_web_search: Support::Shim,
        openai_responses_image_generation: Support::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        anthropic_messages_web_search: Support::Shim,
        anthropic_messages_strip_billing_attribution: true,
        gemini_generate_content_web_search: Support::Shim,
        gemini_generate_content_url_context: Support::Shim,
        ..UpstreamOptionValues::default()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AzureUpstreamConfig {
    pub endpoint: String,
    pub api_key: String,
}

fn malformed<T>(reason: &str) -> Result<T, ValidationError> {
    Err(ValidationError(format!("Malformed azure upstream config: {reason}")))
}

/// `validateAzureManualModels`.
pub fn validate_azure_manual_models(value: Option<&Value>) -> Result<Vec<UpstreamModelConfig>, ValidationError> {
    let models = models_field(value, KIND)?;
    if models.is_empty() {
        return malformed("models must be a non-empty array");
    }
    if models.iter().any(|model| model.kind == ModelKind::Rerank) {
        return malformed("rerank models require a custom upstream");
    }
    // Foundry's decision models speak System One and nothing else.
    let states_target = |model: &UpstreamModelConfig| model.decision_target.is_some();
    if models
        .iter()
        .any(|model| model.kind == ModelKind::Decision && states_target(model))
    {
        return malformed("decision target is not configurable on this upstream");
    }
    Ok(models)
}

/// `parseAzureUpstreamConfig`.
pub fn parse_azure_upstream_config(config: &Value) -> Result<AzureUpstreamConfig, ValidationError> {
    let Some(config) = config.as_object() else {
        return malformed("config must be an object");
    };
    Ok(AzureUpstreamConfig {
        endpoint: endpoint::endpoint_field(config.get("endpoint"))?,
        api_key: non_empty_string_field(config.get("apiKey"), "azure upstream config: apiKey")?,
    })
}

/// `assertAzureUpstreamRecord`: the configuration of a record of this kind.
pub fn azure_config(record: &UpstreamRecord) -> Result<AzureUpstreamConfig, ValidationError> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected azure upstream record, got {}",
            record.kind
        )));
    }
    parse_azure_upstream_config(&record.config)
}

/// `projectAzureModels`.
fn project_models(record: &UpstreamRecord, manual_models: &[UpstreamModelConfig]) -> Result<Vec<UpstreamModel>> {
    azure_config(record)?;
    let models = manual_models.iter().map(|manual| {
        let layers = [Some(&record.option_overrides), manual.option_overrides.as_ref()];
        let kind = manual.endpoints.kind();
        let scope = manual.opaque_blob_compatibility_scope.clone();
        Ok(UpstreamModel {
            id: manual.public_model_id().to_owned(),
            display_name: manual.display_name.clone(),
            owned_by: None,
            created: None,
            limits: manual.limits.unwrap_or_default(),
            kind,
            pricing: manual.pricing.clone(),
            generation: manual.generation.clone().filter(|_| kind == ModelKind::Generation),
            endpoints: manual.endpoints,
            upstream_model_id: manual.upstream_model_id.clone(),
            opaque_blob_compatibility_scope: scope.unwrap_or(OpaqueBlobCompatibilityScope {
                bind_to_upstream: true,
                key: None,
            }),
            upstream_data: Some(json!({ "upstreamModelId": manual.upstream_model_id })),
            rerank_target: None,
            decision_target: (kind == ModelKind::Decision).then_some(DecisionTarget {
                protocol: DecisionProtocol::TypesafeSystemone,
                path: None,
            }),
            options: default_options().resolve(layers)?,
            option_overrides: None,
        })
    });
    models.collect()
}

/// `azureUpstreamRegistration`.
pub struct AzureUpstream {
    pipelines: UpstreamPipelines,
}

impl Default for AzureUpstream {
    fn default() -> Self {
        Self {
            pipelines: pipelines::azure_pipelines(),
        }
    }
}

impl Upstream for AzureUpstream {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn default_options(&self) -> UpstreamOptionValues {
        default_options()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode {
        UpstreamCatalogMode::LocalManual
    }

    fn pipelines(&self) -> &UpstreamPipelines {
        &self.pipelines
    }

    fn get_models<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        manual_models: &'c [UpstreamModelConfig],
        _: UpstreamAccess,
    ) -> BoxFuture<'c, Result<Vec<UpstreamModel>>> {
        Box::pin(async move { project_models(record, manual_models) })
    }

    fn project_manual_models(
        &self,
        record: &UpstreamRecord,
        manual_models: &[UpstreamModelConfig],
    ) -> Result<Vec<UpstreamModel>> {
        project_models(record, manual_models)
    }
}
