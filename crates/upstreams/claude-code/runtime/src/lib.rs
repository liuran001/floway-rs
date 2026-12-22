//! Port of Floway's `upstreams/claude-code/{shared,runtime}`: Claude
//! subscriptions, by the sign-in of Claude Code.

mod access_token;
pub mod auth;
mod config;
mod models;
mod pipelines;
mod pricing;
mod quota;
mod state;
mod usage_probe;
mod validation;

use std::sync::Arc;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, is_usage_refresh_due};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{InlineSystem, ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};

pub use access_token::{AccessTokens, Token};
pub use config::{assert_config, assert_record};
pub use pricing::pricing_for_public_model;
pub use state::{AccessToken, Account};
pub use usage_probe::{UsageProbe, fetch_usage, merge_usage, persist_usage};

pub const KIND: &str = "claude-code";

/// `CLAUDE_CODE_DEFAULT_OPTIONS`. Hosted tools stay with Anthropic: what a
/// client of Messages asks is sent on as it is. So does the block by which
/// Claude Code tells how it is billed, without which a request would not count
/// against the plan.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        inline_system: InlineSystem::RewriteDisallowed,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        ..UpstreamOptionValues::default()
    }
}

/// `claudeCodeUpstreamRegistration`.
pub struct ClaudeCodeUpstream {
    tokens: Arc<AccessTokens>,
    pipelines: UpstreamPipelines,
}

impl Default for ClaudeCodeUpstream {
    fn default() -> Self {
        let tokens = Arc::new(AccessTokens::default());
        Self {
            pipelines: pipelines::claude_code_pipelines(tokens.clone()),
            tokens,
        }
    }
}

impl ClaudeCodeUpstream {
    /// `ensureClaudeCodeAccessToken`.
    pub async fn access_token(&self, record: &UpstreamRecord, access: &UpstreamAccess, force: bool) -> Result<Token> {
        let (repo, fetcher) = (access.repo.clone(), access.fetcher.clone());
        let lease = self.tokens.acquire(&record.id, repo, fetcher, force, None).await?;
        Ok(lease.entry)
    }

    /// `runClaudeCodeScheduledTask`. Setup tokens may not ask for the usage.
    /// <https://github.com/Wei-Shaw/sub2api/blob/3a6fd1c9db07203ca308aaba69e502bc1f35b307/backend/internal/service/account_usage_service.go#L477-L491>
    async fn refresh_usage(&self, record: &UpstreamRecord, access: UpstreamAccess) -> Result<()> {
        let account = Account::read(&record.state)?;
        let last = account.usage_observed_at().map(|at| at as i64);
        let is_asked = account.is_active() && account.is_oauth();
        if !is_asked || !is_usage_refresh_due(record, last, access.repo.now_ms()) {
            return Ok(());
        }
        let token = self.access_token(record, &access, false).await?;
        let probe = fetch_usage(&token.entry.token, &*access.fetcher, || access.repo.now_ms()).await?;
        persist_usage(&record.id, probe, &*access.repo).await
    }
}

impl Upstream for ClaudeCodeUpstream {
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
            assert_record(record)?;
            Account::read(&record.state)?;
            let options = default_options().resolve([Some(&record.option_overrides)])?;
            let token = self.access_token(record, &access, false).await?;
            models::fetch_models(&token.entry.token, &*access.fetcher, &options).await
        })
    }

    fn run_scheduled_task<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        access: UpstreamAccess,
    ) -> Option<BoxFuture<'c, Result<()>>> {
        Some(Box::pin(self.refresh_usage(record, access)))
    }
}
