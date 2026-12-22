//! Port of Floway's `upstreams/ollama/{shared,runtime}`: ollama.com and
//! servers of one's own.

pub mod account_usage;
mod api;
mod config;
mod models;
mod pipelines;
mod pricing;
mod probes;
mod state;

use std::sync::Arc;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{ResponsesCompaction, ResponsesStore, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};

pub use config::{OllamaUpstreamConfig, ollama_config, parse_ollama_upstream_config, validate_ollama_manual_models};
pub use probes::{Probes, refresh_usage};
pub use state::{Account, OllamaUpstreamState, UsageObservation, UsageProbe};

pub const KIND: &str = "ollama";

/// `OLLAMA_DEFAULT_OPTIONS`.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        // Ollama has custom tools in neither of OpenAI's protocols.
        openai_chat_completions_custom_tools: Support::Shim,
        openai_responses_custom_tools: Support::Shim,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_web_search: Support::Shim,
        openai_responses_image_generation: Support::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        // As of October 2026, Ollama ignores `previous_response_id` without a
        // word: the next turn of a kept conversation would have no history.
        openai_responses_store: ResponsesStore::ForceFalse,
        anthropic_messages_web_search: Support::Shim,
        anthropic_messages_strip_billing_attribution: true,
        gemini_generate_content_web_search: Support::Shim,
        gemini_generate_content_url_context: Support::Shim,
        ..UpstreamOptionValues::default()
    }
}

/// `ollamaUpstreamRegistration`.
pub struct OllamaUpstream {
    pipelines: UpstreamPipelines,
    /// For the dashboard, which has accounts read on demand.
    pub probes: Arc<Probes>,
}

impl Default for OllamaUpstream {
    fn default() -> Self {
        let probes = Arc::new(Probes::default());
        Self {
            pipelines: pipelines::ollama_pipelines(&probes),
            probes,
        }
    }
}

impl Upstream for OllamaUpstream {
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

    fn same_remote_connection(&self, previous: &UpstreamRecord, next: &UpstreamRecord) -> Result<bool> {
        let (previous, next) = (ollama_config(previous)?, ollama_config(next)?);
        Ok(previous.base_url == next.base_url && previous.api_key == next.api_key)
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

    fn run_scheduled_task<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        access: UpstreamAccess,
    ) -> Option<BoxFuture<'c, Result<()>>> {
        Some(Box::pin(probes::run_scheduled_task(record, access)))
    }
}
