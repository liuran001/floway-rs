//! Port of Floway's `upstreams/vertex/{shared,runtime}`: Google Vertex AI. The
//! operator states every model; there is no listing to ask.

mod access_token;
mod config;
mod credentials;
mod endpoints;
mod model_id;
mod pipelines;
mod state;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_protocols::decision::DecisionProtocol;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model::{DecisionTarget, UpstreamModel};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};

pub use config::{
    VertexUpstreamConfig, parse_vertex_upstream_config, state_survives_config_change, validate_vertex_manual_models,
    vertex_config,
};
pub use state::VertexUpstreamState;

pub const KIND: &str = "vertex";

/// `VERTEX_DEFAULT_OPTIONS`.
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

/// `projectVertexModels`.
fn project_models(record: &UpstreamRecord, manual_models: &[UpstreamModelConfig]) -> Result<Vec<UpstreamModel>> {
    vertex_config(record)?;
    let models = manual_models.iter().map(|manual| {
        let model = manual.project(&default_options(), &record.option_overrides)?;
        Ok(UpstreamModel {
            decision_target: (model.kind == ModelKind::Decision).then_some(DecisionTarget {
                protocol: DecisionProtocol::GeminiDecisions,
                path: None,
            }),
            upstream_data: None,
            ..model
        })
    });
    models.collect()
}

/// `vertexUpstreamRegistration`.
pub struct VertexUpstream {
    pipelines: UpstreamPipelines,
}

impl Default for VertexUpstream {
    fn default() -> Self {
        Self {
            pipelines: pipelines::vertex_pipelines(),
        }
    }
}

impl Upstream for VertexUpstream {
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
