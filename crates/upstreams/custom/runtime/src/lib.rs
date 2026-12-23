//! Port of Floway's `upstreams/custom/runtime` and `upstreams/custom/shared`:
//! any provider that serves one or more supported protocols under a base URL
//! with a static credential.
//!
//! The protocol of a call chooses the header of the credential. The base URL
//! has no API prefix and is joined to the path of the protocol. Models come
//! from the operator's rows and, unless switched off, from the provider's own
//! listing.

mod config;
mod infer_endpoints;
mod ingress_header_rules;
mod models;
mod pipelines;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::client_profiles::claude_code_client_profile_options;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{InlineSystem, ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::Value;

pub use config::{
    CustomAuthStyle, CustomModelsFetch, CustomUpstreamConfig, IngressHeaderRule, RESPONSES_RETENTION_MAX_SECONDS,
    custom_config, parse_custom_upstream_config, validate_custom_manual_models,
};
pub use ingress_header_rules::{IngressHeaderNameIssue, ingress_header_name_issue, is_ingress_header_value};

pub const KIND: &str = "custom";

/// `CUSTOM_DEFAULT_OPTIONS`. Most OpenAI-compatible providers refuse tools of
/// the type `custom`; operators of official OpenAI choose `native`. The
/// billing header of Claude Code clients means something to Anthropic's
/// subscription endpoint alone and would spoil the prompt cache elsewhere.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        inline_system: InlineSystem::Keep,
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

/// `customUpstreamRegistration`.
pub struct CustomUpstream {
    pipelines: UpstreamPipelines,
}

impl Default for CustomUpstream {
    fn default() -> Self {
        Self {
            pipelines: pipelines::custom_pipelines(),
        }
    }
}

impl Upstream for CustomUpstream {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn default_options(&self) -> UpstreamOptionValues {
        default_options()
    }

    fn option_defaults_for_record(&self, record: &UpstreamRecord) -> UpstreamOptionValues {
        if record.config.get("clientProfile").and_then(Value::as_str) == Some("claude-code") {
            default_options()
                .resolve([Some(&claude_code_client_profile_options())])
                .expect("claude-code client profile options are valid")
        } else {
            default_options()
        }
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
        let (previous, next) = (custom_config(previous)?, custom_config(next)?);
        Ok(previous.base_url == next.base_url
            && previous.api_key == next.api_key
            && previous.endpoints == next.endpoints
            && previous.models_fetch == next.models_fetch)
    }

    fn get_models<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        manual_models: &'c [UpstreamModelConfig],
        access: UpstreamAccess,
    ) -> BoxFuture<'c, Result<Vec<UpstreamModel>>> {
        Box::pin(async move {
            let config = custom_config(record)?;
            let mut models = models::project_manual_models(record, manual_models)?;
            if config.models_fetch.enabled {
                let listed = models::fetch_models(&config, &*access.fetcher).await?;
                models.extend(models::project_listed_models(record, &config, manual_models, listed)?);
            }
            Ok(models)
        })
    }

    fn project_manual_models(
        &self,
        record: &UpstreamRecord,
        manual_models: &[UpstreamModelConfig],
    ) -> Result<Vec<UpstreamModel>> {
        models::project_manual_models(record, manual_models)
    }
}
