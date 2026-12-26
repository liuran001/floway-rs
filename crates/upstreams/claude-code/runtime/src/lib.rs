//! Port of Floway's `upstreams/claude-code/{shared,runtime}`: Claude.ai
//! subscription accounts through Claude Code's OAuth and setup-token flows.

mod access_token;
pub mod auth;
mod client_profile;
mod config;
mod constants;
mod models;
mod pipelines;
mod pricing;
mod quota;
mod state;
mod terminal_sentinel;
mod usage_probe;

use std::sync::Arc;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, is_usage_refresh_due};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{InlineSystem, ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};

pub use access_token::{AccessTokenLease, AccessTokens, Holder};
pub use config::{
    ClaudeCodeAccountIdentity, ClaudeCodeUpstreamConfig, SubscriptionType, assert_claude_code_upstream_config,
    assert_claude_code_upstream_record,
};
pub use models::{alias_from_api_id, build_catalog, fetch_models_list, generation_from_capabilities};
pub use pipelines::ClaudeCodeRuntimeCaches;
pub use pricing::pricing_for_public_model;
pub use quota::{
    ClaudeCodeQuotaOverage, ClaudeCodeQuotaSevenDay, ClaudeCodeQuotaSnapshot, ClaudeCodeQuotaWindow,
    assert_claude_code_quota_snapshot, claude_code_rate_limited_until, parse_claude_code_quota_headers,
};
pub use state::{
    AccountHealth, ClaudeCodeAccessTokenEntry, ClaudeCodeAccountCredential, ClaudeCodeQuotaSnapshotEntry,
    ClaudeCodeUpstreamState, ClaudeCodeUsageProbeSnapshotEntry, TokenKind, claude_code_probe_metrics,
    claude_code_quota_metrics, read_claude_code_upstream_state, replace_sole_account,
};
pub use terminal_sentinel::{ClaudeCodeTerminalSentinel, detect_terminal_sentinel, is_fast_mode_entitlement_error};
pub use usage_probe::{
    ClaudeCodeUsageProbeResult, UsageProbeCache, fetch_usage_probe, merge_usage_probe, persist_usage_probe,
};

pub const KIND: &str = "claude-code";

/// `CLAUDE_CODE_DEFAULT_OPTIONS`.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        inline_system: InlineSystem::RewriteDisallowed,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        anthropic_messages_strip_billing_attribution: false,
        ..UpstreamOptionValues::default()
    }
}

/// `claudeCodeUpstreamRegistration`.
pub struct ClaudeCodeUpstream {
    tokens: Arc<AccessTokens>,
    caches: Arc<ClaudeCodeRuntimeCaches>,
    usage_probes: Arc<UsageProbeCache>,
    pipelines: UpstreamPipelines,
}

impl Default for ClaudeCodeUpstream {
    fn default() -> Self {
        let tokens = Arc::new(AccessTokens::default());
        let caches = Arc::new(ClaudeCodeRuntimeCaches::default());
        let usage_probes = Arc::new(UsageProbeCache::default());
        Self {
            pipelines: pipelines::claude_code_pipelines(&tokens, &caches),
            tokens,
            caches,
            usage_probes,
        }
    }
}

impl ClaudeCodeUpstream {
    /// The tokens that requests and control-plane routes share so no two
    /// refresh an account at once.
    pub fn tokens(&self) -> &AccessTokens {
        &self.tokens
    }

    /// Runtime caches shared across data-plane requests (device profiles and
    /// temporary overload/rate-limit cooldowns).
    pub fn caches(&self) -> &ClaudeCodeRuntimeCaches {
        &self.caches
    }

    /// Single-flight cached `/api/oauth/usage` probe store shared by control
    /// plane and scheduled refreshes.
    pub fn usage_probes(&self) -> &UsageProbeCache {
        &self.usage_probes
    }

    async fn models(&self, record: &UpstreamRecord, access: UpstreamAccess) -> Result<Vec<UpstreamModel>> {
        assert_claude_code_upstream_record(record)?;
        read_claude_code_upstream_state(&record.state)?;
        let resolved_options = default_options().resolve([Some(&record.option_overrides)])?;
        let holder = Holder {
            upstream_id: record.id.clone(),
            repo: access.repo.clone(),
            fetcher: access.fetcher.clone(),
        };
        let lease = self.tokens.acquire(holder, false, None).await?;
        let api_models = models::fetch_models_list(&lease.entry.token, &*access.fetcher).await?;
        Ok(models::build_catalog(&api_models, &resolved_options))
    }

    /// `runClaudeCodeScheduledTask`.
    async fn refresh_usage(&self, record: &UpstreamRecord, access: UpstreamAccess) -> Result<()> {
        let state = read_claude_code_upstream_state(&record.state)?;
        let account = state.sole();
        // Setup tokens carry only user:inference; usage requires user:profile.
        // https://github.com/Wei-Shaw/sub2api/blob/3a6fd1c9db07203ca308aaba69e502bc1f35b307/backend/internal/service/account_usage_service.go#L477-L491
        if account.state != AccountHealth::Active || account.token_kind != TokenKind::OAuth {
            return Ok(());
        }
        let last_observed = account.usage_probe_snapshot.as_ref().map(|s| s.fetched_at as i64);
        if !is_usage_refresh_due(record, last_observed, access.repo.now_ms()) {
            return Ok(());
        }
        let holder = Holder {
            upstream_id: record.id.clone(),
            repo: access.repo.clone(),
            fetcher: access.fetcher.clone(),
        };
        let lease = self.tokens.acquire(holder, false, None).await?;
        let probe = self
            .usage_probes
            .fetch_cached(
                &record.id,
                lease.entry.token,
                access.fetcher.clone(),
                access.repo.now_ms(),
                false,
            )
            .await?;
        persist_usage_probe(&record.id, &probe, &*access.repo).await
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
        Box::pin(self.models(record, access))
    }

    fn run_scheduled_task<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        access: UpstreamAccess,
    ) -> Option<BoxFuture<'c, Result<()>>> {
        Some(Box::pin(self.refresh_usage(record, access)))
    }
}
