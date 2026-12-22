//! Port of Floway's `upstreams/kimi-code/{shared,runtime}`: the coding
//! subscriptions of Kimi.

mod config;
mod model_name;
mod models;
mod pipelines;
mod pricing;
mod probes;
mod state;
pub mod usage;
mod validation;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};

pub use config::{
    KimiCodeUpstreamConfig, Region, kimi_code_config, parse_kimi_code_upstream_config, state_survives_config_change,
};
pub use models::fetch_models;
pub use pricing::pricing_for_public_model;
pub use probes::{ProbeKind, refresh};
pub use state::{KimiCodeUpstreamState, Observation, Probe, read_kimi_code_account};

pub const KIND: &str = "kimi-code";

/// `KIMI_CODE_DEFAULT_OPTIONS`.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        openai_chat_completions_custom_tools: Support::Shim,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_web_search: Support::Shim,
        openai_responses_image_generation: Support::Shim,
        openai_responses_collaboration: Support::Shim,
        // Responses takes no custom tool but `apply_patch` with
        // `format: { type: "grammar", syntax: "lark" }`. Others, such as `exec`
        // of Codex's Code Mode, are refused ("Unsupported custom tool: 'exec'.
        // Only 'apply_patch' is supported."), and so are formats of `text` or
        // `regex` and none. Even the input of `apply_patch` is made into a call
        // with the JSON `{"arg1": ...}`, which the deltas then show.
        // https://github.com/openai/codex/blob/4d15794336668d6098c0e36eb8e96cbbbfdb1d2d/codex-rs/core/src/tools/code_mode/execute_spec.rs
        openai_responses_custom_tools: Support::Shim,
        // Responses refuses an `agent_message` ("input.0: item type
        // \"agent_message\" is not supported"), so the task of a sub-agent of
        // Codex would not reach the model.
        // https://github.com/openai/codex/blob/0a2eb4696c26ac33204bcd255721ab30220a4774/codex-rs/protocol/src/models.rs#L1036-L1046
        openai_responses_agent_messages: Support::Shim,
        // Responses refuses a `function_call_output` without `call_id`
        // ("Invalid request: tool_call_id  is not found"), so what Codex adds
        // of its own, such as the objective of `/goal`, would fail the request.
        // https://github.com/openai/codex/issues/43515
        openai_responses_standalone_tool_output: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        anthropic_messages_web_search: Support::Shim,
        anthropic_messages_strip_billing_attribution: true,
        gemini_generate_content_web_search: Support::Shim,
        gemini_generate_content_url_context: Support::Shim,
        ..UpstreamOptionValues::default()
    }
}

/// `kimiCodeUpstreamRegistration`.
pub struct KimiCodeUpstream {
    pipelines: UpstreamPipelines,
}

impl Default for KimiCodeUpstream {
    fn default() -> Self {
        Self {
            pipelines: pipelines::kimi_code_pipelines(),
        }
    }
}

impl Upstream for KimiCodeUpstream {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn default_options(&self) -> UpstreamOptionValues {
        default_options()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode {
        UpstreamCatalogMode::Remote
    }

    fn pipelines(&self) -> &UpstreamPipelines {
        &self.pipelines
    }

    fn get_models<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        _: &'c [UpstreamModelConfig],
        access: UpstreamAccess,
    ) -> BoxFuture<'c, Result<Vec<UpstreamModel>>> {
        Box::pin(async move {
            let config = kimi_code_config(record)?;
            let options = default_options().resolve([Some(&record.option_overrides)])?;
            fetch_models(&config, &*access.fetcher, &options).await
        })
    }

    fn run_scheduled_task<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        access: UpstreamAccess,
    ) -> Option<BoxFuture<'c, Result<()>>> {
        Some(Box::pin(probes::run_scheduled_task(record, access)))
    }
}
