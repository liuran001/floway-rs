//! The persisted upstream record. Port of
//! `upstreams/core/shared/src/record.ts`.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ValidationError;
use crate::model_prefix::ModelPrefixConfig;
use crate::options::UpstreamOptionOverrides;
use crate::proxy_fallback_list::ProxyFallbackEntry;

/// `UPSTREAM_KIND_PATTERN`, `/^[a-z0-9][a-z0-9-]*$/`.
pub fn is_valid_upstream_kind(kind: &str) -> bool {
    !kind.starts_with('-')
        && !kind.is_empty()
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `assertUpstreamKind`: slug syntax only. Which kinds a deployment supports
/// belongs to the upstream registry.
pub fn assert_upstream_kind(kind: &str) -> Result<(), ValidationError> {
    if is_valid_upstream_kind(kind) {
        Ok(())
    } else {
        Err(ValidationError::new(format!("Invalid upstream kind: {kind}")))
    }
}

/// `UpstreamRecord`. `config` is opaque to everything but the owning upstream
/// package; `state` is gateway-written runtime data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamRecord {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub usage_refresh_interval_minutes: i64,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
    pub config: Value,
    /// `null` when the upstream has no runtime state.
    pub state: Value,
    pub option_overrides: UpstreamOptionOverrides,
    /// Ids the operator switched off, matched against the upstream-emitted id
    /// before any model prefix is applied. May name ids no longer live.
    #[serde(rename = "disabledPublicModelIds")]
    pub disabled_public_model_ids: Vec<String>,
    pub proxy_fallback_list: Vec<ProxyFallbackEntry>,
    /// `None`: models are addressed and listed by their bare upstream id.
    pub model_prefix: Option<ModelPrefixConfig>,
    pub hue: i64,
}

/// `UpstreamCatalogMode`: where an upstream's models come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpstreamCatalogMode {
    /// Only the upstream's own listing.
    Remote,
    /// Only the operator's rows.
    LocalManual,
    /// The operator's rows over the listing.
    Hybrid,
}

/// `UpstreamSnapshot`: what a request reads of an upstream.
pub struct UpstreamSnapshot {
    pub id: String,
    pub kind: String,
    pub version: i64,
    pub config: Value,
    pub proxy_fallback_list: Vec<ProxyFallbackEntry>,
    parsed: OnceLock<Arc<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for UpstreamSnapshot {
    /// Without the configuration, which holds credentials.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut shown = f.debug_struct("UpstreamSnapshot");
        shown.field("id", &self.id).field("kind", &self.kind);
        shown.field("version", &self.version).finish_non_exhaustive()
    }
}

impl UpstreamSnapshot {
    /// `toUpstreamSnapshot`.
    pub fn new(record: &UpstreamRecord, version: i64) -> Self {
        Self {
            id: record.id.clone(),
            kind: record.kind.clone(),
            version,
            config: record.config.clone(),
            proxy_fallback_list: record.proxy_fallback_list.clone(),
            parsed: OnceLock::new(),
        }
    }

    /// `createSnapshotConfigReader`: the configuration as the package of
    /// `kind` reads it, parsed once per snapshot.
    pub fn config<T: Send + Sync + 'static>(
        &self,
        kind: &str,
        parse: impl FnOnce(&Value) -> Result<T, ValidationError>,
    ) -> Result<Arc<T>, ValidationError> {
        if self.kind != kind {
            return Err(ValidationError(format!(
                "Expected {kind} upstream record, got {}",
                self.kind
            )));
        }
        let known = self.parsed.get().cloned();
        if let Some(config) = known.and_then(|config| config.downcast::<T>().ok()) {
            return Ok(config);
        }
        let config = Arc::new(parse(&self.config)?);
        let _ = self.parsed.set(config.clone());
        Ok(config)
    }
}

/// `UpstreamGoneError`: the row a state write targets no longer exists. A
/// best-effort writer tolerates it; a write that must not be lost propagates it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Upstream {upstream_id} disappeared before its state could be written")]
pub struct UpstreamGoneError {
    pub upstream_id: String,
}
