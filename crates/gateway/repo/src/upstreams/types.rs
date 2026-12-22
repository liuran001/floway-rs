//! The upstream shapes of `gateway/repo/src/types.ts`.

use std::ops::Deref;

use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::model_prefix::{AddressableForm, ModelPrefixConfig};
use floway_upstream_shared::record::UpstreamRecord;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamModelsCacheError {
    pub message: String,
    pub at: i64,
    pub failure_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamModelsCacheState {
    pub revision: Option<i64>,
    pub fetched_at: Option<i64>,
    pub last_error: Option<UpstreamModelsCacheError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredUpstreamMeta {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub sort_order: i64,
    pub hue: i64,
}

/// `StoredUpstreamRecord`: the record plus what only the repository writes.
///
/// Every control-plane edit, reorder and successful models refresh advances
/// `version`; state writes and refresh failures check it without advancing it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredUpstreamRecord {
    pub record: UpstreamRecord,
    pub version: i64,
    pub models_cache: UpstreamModelsCacheState,
}

impl Deref for StoredUpstreamRecord {
    type Target = UpstreamRecord;

    fn deref(&self) -> &UpstreamRecord {
        &self.record
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamModelSource {
    Manual,
    Auto,
}

impl UpstreamModelSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamModelEntry {
    pub source: UpstreamModelSource,
    pub model: UpstreamModel,
}

/// What a write does to the models cache columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub enum UpstreamModelsCacheAction {
    #[default]
    Preserve,
    MarkStale,
    ClearCache,
    SetFresh {
        revision: i64,
        fetched_at: i64,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamModelsWritePayload {
    /// Replaces the upstream's `upstream_models` rows with the upstream write.
    pub models: Option<Vec<UpstreamModelEntry>>,
    pub cache_action: UpstreamModelsCacheAction,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnabledUpstreamModelsCacheRow {
    pub id: String,
    pub version: i64,
    pub kind: String,
    pub config: Value,
    pub models_cache: UpstreamModelsCacheState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamSortOrder {
    pub id: String,
    pub sort_order: i64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamInsertInput {
    pub upstream: UpstreamRecord,
    pub manual_models: Option<Vec<UpstreamModelConfig>>,
    pub models_write: Option<UpstreamModelsWritePayload>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamReplaceInput {
    pub previous: StoredUpstreamRecord,
    pub upstream: UpstreamRecord,
    /// `None`: replace the state only when it differs from `previous`.
    pub replace_state: Option<bool>,
    pub manual_models: Option<Vec<UpstreamModelConfig>>,
    pub models_write: Option<UpstreamModelsWritePayload>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsRefreshSuccessInput {
    pub id: String,
    pub version: i64,
    pub revision: i64,
    pub fetched_at: i64,
    pub models: Vec<UpstreamModelEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ModelsRefreshFailureInput {
    pub id: String,
    pub version: i64,
    pub error: ModelsRefreshError,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ModelsRefreshError {
    pub message: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedUpstreamModelMatch {
    pub matched_input_id: String,
    pub matched_form: AddressableForm,
    pub upstream: std::sync::Arc<StoredUpstreamRecord>,
    pub model: UpstreamModel,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogUpstreamRow {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub hue: i64,
    pub model_prefix: Option<ModelPrefixConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UpstreamCatalogFilter {
    pub include: Option<Vec<String>>,
    pub exclude: Option<Vec<String>>,
    pub preserve_include_order: bool,
}

/// `listCatalog`'s result; `models_by_upstream` lists only upstreams that have
/// a model, in the order SQLite first returned one.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamCatalog {
    pub upstreams: Vec<CatalogUpstreamRow>,
    pub models_by_upstream: Vec<(String, Vec<UpstreamModel>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddressableId {
    pub upstream_id: String,
    pub model_id: String,
    pub addressable_id: String,
}
