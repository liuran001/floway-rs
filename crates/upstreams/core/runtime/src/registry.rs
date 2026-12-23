//! What the gateway knows of each vendor integration. Port of
//! `upstreams/core/runtime/src/registry.ts` and `scheduled.ts`.
//!
//! Floway's own integrations are the only ones, so the TS registry's plugin
//! layer and its versions are gone.

use std::sync::Arc;

use anyhow::Result;
use floway_http::{BoxFuture, Fetcher};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::UpstreamOptionValues;
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::Value;

use crate::ops::UpstreamPipelines;
use crate::services::UpstreamRuntimeRepo;

/// What an integration reaches its upstream and its state through outside of
/// client requests.
#[derive(Clone)]
pub struct UpstreamAccess {
    pub fetcher: Arc<dyn Fetcher>,
    pub repo: Arc<dyn UpstreamRuntimeRepo>,
}

/// `UpstreamRegistration`.
pub trait Upstream: Send + Sync {
    fn kind(&self) -> &'static str;

    fn default_options(&self) -> UpstreamOptionValues;

    /// `optionDefaultsForRecord`: defaults that depend on a record's own
    /// configuration (such as a custom upstream with a client profile).
    fn option_defaults_for_record(&self, _record: &UpstreamRecord) -> UpstreamOptionValues {
        self.default_options()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode;

    fn pipelines(&self) -> &UpstreamPipelines;

    /// `upstreamRequiresNetworkForModels`: whether listing the models of an
    /// upstream with this configuration asks it.
    fn requires_network_for_models(&self, _config: &Value) -> Result<bool> {
        Ok(self.catalog_mode() != UpstreamCatalogMode::LocalManual)
    }

    /// Whether both records list the same remote models.
    fn same_remote_connection(&self, _previous: &UpstreamRecord, _next: &UpstreamRecord) -> Result<bool> {
        Ok(false)
    }

    fn get_models<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        manual_models: &'c [UpstreamModelConfig],
        access: UpstreamAccess,
    ) -> BoxFuture<'c, Result<Vec<UpstreamModel>>>;

    /// The operator's rows as models, without asking the upstream.
    fn project_manual_models(
        &self,
        _record: &UpstreamRecord,
        _manual_models: &[UpstreamModelConfig],
    ) -> Result<Vec<UpstreamModel>> {
        Ok(Vec::new())
    }

    /// Work between requests, such as refreshing quotas. `None` for none.
    fn run_scheduled_task<'c>(
        &'c self,
        _record: &'c UpstreamRecord,
        _access: UpstreamAccess,
    ) -> Option<BoxFuture<'c, Result<()>>> {
        None
    }
}

/// `runScheduledUsageRefresh`'s condition: whether usage last seen at
/// `last_observed_at` is due again.
pub fn is_usage_refresh_due(record: &UpstreamRecord, last_observed_at: Option<i64>, now: i64) -> bool {
    let interval = record.usage_refresh_interval_minutes;
    record.enabled && interval != 0 && last_observed_at.is_none_or(|last| now - last >= interval * 60_000)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Upstream \"{0}\" is not registered in upstreamRegistry")]
pub struct UnknownUpstreamError(pub String);

#[derive(Clone)]
pub struct UpstreamRegistry(Arc<[Arc<dyn Upstream>]>);

impl UpstreamRegistry {
    pub fn new(upstreams: Vec<Arc<dyn Upstream>>) -> Self {
        Self(upstreams.into())
    }

    pub fn find(&self, kind: &str) -> Option<&Arc<dyn Upstream>> {
        self.0.iter().find(|upstream| upstream.kind() == kind)
    }

    pub fn get(&self, kind: &str) -> Result<&Arc<dyn Upstream>, UnknownUpstreamError> {
        self.find(kind).ok_or_else(|| UnknownUpstreamError(kind.to_owned()))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Upstream>> {
        self.0.iter()
    }
}
