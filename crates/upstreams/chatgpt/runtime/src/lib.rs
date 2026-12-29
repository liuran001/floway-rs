//! Port of Floway's `upstreams/chatgpt/{shared,runtime}`: ChatGPT
//! subscriptions, by the sign-in of Codex.

mod access_token;
pub mod auth;
mod config;
mod constants;
mod ids;
mod models;
mod payload;
mod pipelines;
mod pricing;
mod quota;
mod rate_limit_resets;
mod request;
mod responses_lite;
mod responses_output;
mod state;
mod usage_probe;
mod validation;

use std::sync::Arc;

use anyhow::{Error, Result};
use floway_http::BoxFuture;
use floway_json::read_finite;
use floway_upstream_runtime::oauth::find_error;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, is_usage_refresh_due};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{
    InstructionRole, ResponsesCompaction, ResponsesStore, Support, UpstreamOptionOverrides, UpstreamOptionValues,
};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::json;

pub use access_token::{AccessOnlyError, AccessTokens, Holder, Known};
pub use config::{Identity, parse_config, patch_identity, record_identity};
pub use pricing::pricing_for_public_model;
pub use quota::{Snapshot, clear_quota, put_quota, quota};
pub use rate_limit_resets::{ResetRequestError, consume_reset_credit, fetch_reset_credits};
pub use state::{AccessToken, Account, Ended, OnMissing, Plan, end_account};
pub use usage_probe::fetch_usage;

pub const KIND: &str = "chatgpt";

/// `CHATGPT_DEFAULT_OPTIONS`.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        instruction_role: InstructionRole::Developer,
        openai_responses_compaction: ResponsesCompaction::Shim,
        // ChatGPT's `/codex/responses` backend does not serve the Responses
        // hosted `image_generation` tool; Codex dispatches image generation
        // through standalone `/codex/images/*` endpoints. Default to Floway's
        // shim so hosted `image_generation` requests route through the image
        // pipeline (including ChatGPT's own `gpt-image-2`).
        // https://github.com/openai/codex/blob/8eb11e410dab255ba2cb9ab4545b73e4805a3e1a/codex-rs/core/src/tools/spec_plan.rs#L986-L1016
        // https://github.com/openai/codex/blob/8eb11e410dab255ba2cb9ab4545b73e4805a3e1a/codex-rs/ext/image-generation/src/backend.rs#L81-L120
        openai_responses_image_generation: Support::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        openai_responses_store: ResponsesStore::ForceFalse,
        anthropic_messages_strip_billing_attribution: true,
        ..UpstreamOptionValues::default()
    }
}

/// `chatgptUpstreamRegistration`.
pub struct ChatGPTUpstream {
    tokens: Arc<AccessTokens>,
    pipelines: UpstreamPipelines,
}

impl Default for ChatGPTUpstream {
    fn default() -> Self {
        let tokens = Arc::new(AccessTokens::default());
        Self {
            pipelines: pipelines::chatgpt_pipelines(&tokens),
            tokens,
        }
    }
}

impl ChatGPTUpstream {
    /// The tokens that requests use as well, so that no two refresh one at
    /// once.
    pub fn tokens(&self) -> &AccessTokens {
        &self.tokens
    }

    /// An access token for something else than a request. An account whose
    /// session has ended is kept as such.
    async fn access_token(&self, holder: Holder) -> Result<AccessToken> {
        let acquired = self.tokens.acquire(holder.clone(), false, Known::default()).await;
        let error: Error = match acquired {
            Ok(lease) => return Ok(lease.entry),
            Err(error) => error,
        };
        if let Some(ended) = find_error::<auth::oauth::SessionTerminatedError>(&error) {
            let (repo, id) = (&*holder.repo, &holder.upstream_id);
            let account_id = holder.account_id.as_deref();
            end_account(
                repo,
                id,
                account_id,
                Ended::RefreshFailed,
                &ended.message,
                OnMissing::Fail,
            )
            .await?;
        }
        Err(error)
    }

    /// `getChatGPTModels`.
    async fn models(&self, record: &UpstreamRecord, access: UpstreamAccess) -> Result<Vec<UpstreamModel>> {
        let identity = record_identity(record)?;
        Account::read(&record.state)?;
        // Hosted tools are not among what requests of Responses Lite may have.
        let lite = json!({ "openaiResponsesWebSearch": "shim" });
        let lite = UpstreamOptionOverrides(lite.as_object().cloned().unwrap_or_default());
        let options = models::CatalogOptions {
            standard: default_options().resolve([Some(&record.option_overrides)])?,
            lite: default_options().resolve([Some(&lite), Some(&record.option_overrides)])?,
        };
        let account_id = identity.account_id.clone();
        let holder = holder(record, account_id, &access, OnMissing::Fail);
        let token = self.access_token(holder).await?;
        let plan = token.plan.as_ref().map(|plan| plan.kind.as_str());
        let plan = plan.or(identity.plan_type.as_deref());
        let account_id = identity.account_id.as_deref();
        models::fetch_models(&token.token, account_id, plan, &*access.fetcher, &options).await
    }

    /// `runChatGPTScheduledTask`.
    async fn refresh_usage(&self, record: &UpstreamRecord, access: UpstreamAccess) -> Result<()> {
        let account = Account::read(&record.state)?;
        let snapshots = account.quota_snapshots().into_iter().flatten();
        let fetched_at = snapshots.filter_map(|(_, entry)| entry.get("fetchedAt").and_then(read_finite));
        let oldest = fetched_at.reduce(f64::min).map(|at| at as i64);
        if !account.is_active() || !is_usage_refresh_due(record, oldest, access.repo.now_ms()) {
            return Ok(());
        }
        let account_id = record_identity(record)?.account_id;
        let holder = holder(record, account_id.clone(), &access, OnMissing::Ignore);
        let token = self.access_token(holder).await?;
        let account_id = account_id.as_deref();
        let now = || access.repo.now_ms();
        for snapshot in fetch_usage(&token.token, account_id, &*access.fetcher, now).await? {
            put_quota(&*access.repo, &record.id, account_id, snapshot).await?;
        }
        Ok(())
    }
}

fn holder(
    record: &UpstreamRecord,
    account_id: Option<String>,
    access: &UpstreamAccess,
    on_missing: OnMissing,
) -> Holder {
    Holder {
        upstream_id: record.id.clone(),
        account_id,
        repo: access.repo.clone(),
        fetcher: access.fetcher.clone(),
        on_missing,
    }
}

impl Upstream for ChatGPTUpstream {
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
