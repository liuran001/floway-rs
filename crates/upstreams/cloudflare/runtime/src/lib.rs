//! Port of Floway's `upstreams/cloudflare/{shared,runtime}`: Cloudflare Workers
//! AI. The operator states every model; there is no listing to ask.

mod pipelines;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_json::string::trim;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model::{OpaqueBlobCompatibilityScope, UpstreamModel};
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field, non_empty_string_field};
use floway_upstream_shared::options::{ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::{Value, json};

pub const KIND: &str = "cloudflare";

/// `CLOUDFLARE_DEFAULT_OPTIONS`. Workers AI is compatible with OpenAI rather
/// than OpenAI itself, so everything that may be missing is shimmed.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        openai_chat_completions_custom_tools: Support::Shim,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_web_search: Support::Shim,
        openai_responses_image_generation: Support::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_custom_tools: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        anthropic_messages_web_search: Support::Shim,
        anthropic_messages_strip_billing_attribution: true,
        gemini_generate_content_web_search: Support::Shim,
        gemini_generate_content_url_context: Support::Shim,
        ..UpstreamOptionValues::default()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CloudflareUpstreamConfig {
    pub account_id: String,
    pub api_key: String,
}

fn malformed<T>(reason: &str) -> Result<T, ValidationError> {
    Err(ValidationError(format!(
        "Malformed cloudflare upstream config: {reason}"
    )))
}

/// `validateCloudflareManualModels`.
pub fn validate_cloudflare_manual_models(value: Option<&Value>) -> Result<Vec<UpstreamModelConfig>, ValidationError> {
    let models = models_field(value, KIND)?;
    if models.is_empty() {
        return malformed("models must be a non-empty array");
    }
    if models
        .iter()
        .any(|model| matches!(model.kind, ModelKind::Rerank | ModelKind::Decision))
    {
        return malformed("rerank and decision models require a custom upstream");
    }
    Ok(models)
}

/// `isCloudflareAccountId`. The id becomes one segment of a path.
fn is_account_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// `parseCloudflareUpstreamConfig`.
pub fn parse_cloudflare_upstream_config(config: &Value) -> Result<CloudflareUpstreamConfig, ValidationError> {
    let Some(config) = config.as_object() else {
        return malformed("config must be an object");
    };
    let account_id = non_empty_string_field(config.get("accountId"), "cloudflare upstream config: accountId")?;
    let account_id = trim(&account_id).to_owned();
    if !is_account_id(&account_id) {
        return malformed("accountId must be a safe path segment");
    }
    Ok(CloudflareUpstreamConfig {
        account_id,
        api_key: non_empty_string_field(config.get("apiKey"), "cloudflare upstream config: apiKey")?,
    })
}

/// `assertCloudflareUpstreamRecord`: the configuration of a record of this
/// kind.
pub fn cloudflare_config(record: &UpstreamRecord) -> Result<CloudflareUpstreamConfig, ValidationError> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected cloudflare upstream record, got {}",
            record.kind
        )));
    }
    parse_cloudflare_upstream_config(&record.config)
}

/// `projectCloudflareModels`.
fn project_models(record: &UpstreamRecord, manual_models: &[UpstreamModelConfig]) -> Result<Vec<UpstreamModel>> {
    cloudflare_config(record)?;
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
            decision_target: None,
            options: default_options().resolve(layers)?,
            option_overrides: None,
        })
    });
    models.collect()
}

/// `cloudflareUpstreamRegistration`.
pub struct CloudflareUpstream {
    pipelines: UpstreamPipelines,
}

impl Default for CloudflareUpstream {
    fn default() -> Self {
        Self {
            pipelines: pipelines::cloudflare_pipelines(),
        }
    }
}

impl Upstream for CloudflareUpstream {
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
