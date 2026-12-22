//! Port of Floway's `upstreams/copilot/{shared,runtime}`: seats of GitHub
//! Copilot.

mod chat_completions;
mod compaction;
mod config;
mod device_flow;
mod generation;
mod github;
mod headers;
mod images;
mod item_ids;
mod messages;
mod models;
mod pipelines;
mod pricing;
mod quota;
mod raw_model;
mod responses;
mod state;
mod token;
mod whitespace;

use std::sync::Arc;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, is_usage_refresh_due};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::UpstreamOptionValues;
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};

pub use config::{CopilotUpstreamConfig, CopilotUser, copilot_config, parse_copilot_config};
pub use device_flow::{DeviceFlow, fetch_user, poll_device_flow, start_device_flow};
pub use github::normalize_github_host;
pub use models::default_options;
pub use pricing::pricing_for_public_model;
pub use quota::{Snapshot, fetch_usage, put_quota, put_seat, read_seat, read_usage};
pub use state::{CopilotState, CopilotToken};
pub use token::{CopilotTokens, Seat, TokenRefusedError};

pub const KIND: &str = "copilot";

/// `copilotUpstreamRegistration`.
pub struct CopilotUpstream {
    tokens: Arc<CopilotTokens>,
    pipelines: UpstreamPipelines,
}

impl Default for CopilotUpstream {
    fn default() -> Self {
        let tokens = Arc::new(CopilotTokens::default());
        Self {
            pipelines: pipelines::copilot_pipelines(&tokens),
            tokens,
        }
    }
}

/// `runCopilotScheduledTask`.
async fn refresh_usage(record: &UpstreamRecord, access: UpstreamAccess) -> Result<()> {
    let fetched_at = CopilotState::read(&record.state)?.quota_fetched_at();
    let fetched_at = fetched_at.map(|at| at as i64);
    if !is_usage_refresh_due(record, fetched_at, access.repo.now_ms()) {
        return Ok(());
    }
    let config = copilot_config(record)?;
    quota::refresh(&config, &*access.fetcher, &*access.repo, &record.id).await
}

impl Upstream for CopilotUpstream {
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
        Box::pin(models::fetch_models(&self.tokens, record, access))
    }

    fn run_scheduled_task<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        access: UpstreamAccess,
    ) -> Option<BoxFuture<'c, Result<()>>> {
        Some(Box::pin(refresh_usage(record, access)))
    }
}
